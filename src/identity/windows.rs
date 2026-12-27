use std::ffi::OsString;
use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::mem::size_of_val;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf};
use std::ptr;

use windows_sys::Win32::Storage::FileSystem::{
    FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
    FILE_INFO_BY_HANDLE_CLASS, FILE_NAME_OPENED, FILE_READ_ATTRIBUTES, FILE_STANDARD_INFO,
    FileBasicInfo, FileIdInfo, FileStandardInfo, GetFileInformationByHandleEx,
    GetFinalPathNameByHandleW, GetVolumeInformationByHandleW, VOLUME_NAME_GUID,
};

use super::{Stamp, Volume, changed_file, is_link, system_time, uncertain_key};

pub(super) fn resolve(path: &Path) -> io::Result<Volume> {
    let Ok(file) = metadata_handle(path) else {
        let root = path_root(path);
        return Ok(Volume {
            key: uncertain_key(&root, 0),
            root,
            serial: None,
            reliable: false,
        });
    };
    if is_link(&file.metadata()?) {
        return Err(changed_file(
            "cannot resolve a volume through a reparse point",
        ));
    }
    Ok(resolve_file(path, &file))
}

pub(super) fn observe(path: &Path, metadata: &Metadata, serial: Option<u64>) -> io::Result<Stamp> {
    let Ok(file) = metadata_handle(path) else {
        return Ok(metadata_stamp(metadata));
    };
    let opened = file.metadata()?;
    if is_link(&opened) || !(opened.is_file() || opened.is_dir()) {
        return Err(changed_file("expected a regular file or directory"));
    }
    observe_handle(&file, &opened, serial)
}

pub(super) fn open_file(path: &Path) -> io::Result<File> {
    // SECURITY: Open the final component without following a reparse
    // point, so verification can reject a replacement.
    OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

pub(super) fn observe_file(
    path: &Path,
    file: &File,
    metadata: &Metadata,
    expected: &Volume,
) -> io::Result<Stamp> {
    let opened = resolve_file(path, file);
    if opened.key != expected.key
        || opened.root != expected.root
        || opened.reliable != expected.reliable
    {
        return Err(changed_file("file handle left the observed volume"));
    }
    observe_handle(file, metadata, opened.serial)
}

fn resolve_file(path: &Path, file: &File) -> Volume {
    let serial = query::<FILE_ID_INFO>(file, FileIdInfo).map(|id| id.VolumeSerialNumber);
    let (root, key, persistent_ids) = if let Some((root, guid)) = volume_location(file, path) {
        let key = format!("windows:{guid}:{}", serial.unwrap_or_default());
        (root, key, supports_persistent_ids(file))
    } else {
        let root = path_root(path);
        let key = uncertain_key(&root, serial.unwrap_or_default());
        (root, key, false)
    };
    Volume {
        key,
        root,
        serial,
        reliable: persistent_ids && serial.is_some(),
    }
}

fn observe_handle(file: &File, metadata: &Metadata, serial: Option<u64>) -> io::Result<Stamp> {
    let mut stamp = metadata_stamp(metadata);
    if let Some(id) = query::<FILE_ID_INFO>(file, FileIdInfo) {
        if serial.is_some_and(|expected| id.VolumeSerialNumber != expected) {
            return Err(changed_file("path left the observed volume"));
        }
        if serial.is_some() && id.FileId.Identifier != [0; 16] {
            stamp.object = Some(id.FileId.Identifier.to_vec());
        }
    }
    if let Some(info) = query::<FILE_BASIC_INFO>(file, FileBasicInfo) {
        stamp.modified = file_time(info.LastWriteTime);
        stamp.created = file_time(info.CreationTime);
        stamp.changed = file_time(info.ChangeTime);
    }
    if let Some(info) = query::<FILE_STANDARD_INFO>(file, FileStandardInfo) {
        stamp.links = Some(u64::from(info.NumberOfLinks));
    }
    Ok(stamp)
}

fn metadata_stamp(metadata: &Metadata) -> Stamp {
    Stamp {
        object: None,
        size: metadata.len(),
        modified: metadata.modified().ok().and_then(system_time),
        created: metadata.created().ok().and_then(system_time),
        changed: None,
        links: None,
    }
}

fn metadata_handle(path: &Path) -> io::Result<File> {
    // SECURITY: Open only attributes and observe the final component
    // itself so a replaced name cannot redirect the metadata query.
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

fn volume_location(file: &File, path: &Path) -> Option<(PathBuf, String)> {
    let mut buffer = vec![0u16; 32_768];
    // SAFETY: The handle stays open and the output buffer has the
    // stated capacity in UTF-16 code units.
    let length = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            buffer.as_mut_ptr(),
            32_768,
            VOLUME_NAME_GUID | FILE_NAME_OPENED,
        )
    } as usize;
    if length == 0 || length >= buffer.len() {
        return None;
    }
    let final_path = PathBuf::from(OsString::from_wide(&buffer[..length]));
    let mut parts = final_path.components();
    let Component::Prefix(prefix) = parts.next()? else {
        return None;
    };
    let guid = prefix.as_os_str().to_str()?.to_ascii_lowercase();
    if !guid.starts_with(r"\\?\volume{") || !guid.ends_with('}') {
        return None;
    }
    if parts.next()? != Component::RootDir {
        return None;
    }
    // The open name keeps the path's spelling and namespace for the
    // walk, while the handle supplies the suffix within the volume.
    let root = path.ancestors().nth(parts.count())?;
    Some((root.to_path_buf(), guid))
}

fn supports_persistent_ids(file: &File) -> bool {
    let mut filesystem = [0u16; 16];
    // SAFETY: Optional outputs may be null. The handle and the
    // filesystem name buffer stay valid through the call.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            filesystem.as_mut_ptr(),
            16,
        )
    };
    let end = filesystem
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(filesystem.len());
    ok != 0
        && matches!(
            String::from_utf16_lossy(&filesystem[..end]).as_str(),
            "NTFS" | "ReFS"
        )
}

fn query<T: Default>(file: &File, kind: FILE_INFO_BY_HANDLE_CLASS) -> Option<T> {
    let mut info = T::default();
    let bytes = u32::try_from(size_of_val(&info)).ok()?;
    // SAFETY: Each caller pairs the information class with its Win32
    // struct. The handle and output buffer stay live across the call.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            kind,
            ptr::from_mut(&mut info).cast(),
            bytes,
        )
    };
    (ok != 0).then_some(info)
}

fn path_root(path: &Path) -> PathBuf {
    path.ancestors()
        .take_while(|ancestor| ancestor.is_absolute())
        .last()
        .unwrap_or(path)
        .to_path_buf()
}

fn file_time(ticks: i64) -> Option<i64> {
    const UNIX_EPOCH_TICKS: i128 = 116_444_736_000_000_000;
    // Windows uses 100-ns intervals since 1601. A zero value means
    // this filesystem did not supply the timestamp.
    (ticks > 0).then_some(())?;
    i64::try_from((i128::from(ticks) - UNIX_EPOCH_TICKS) * 100).ok()
}
