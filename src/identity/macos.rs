use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, Metadata};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;

use objc2_foundation::{
    NSArray, NSAutoreleasePool, NSNumber, NSString, NSURL, NSURLVolumeSupportsPersistentIDsKey,
    NSURLVolumeURLKey, NSURLVolumeUUIDStringKey,
};

use super::{Volume, uncertain_key};

pub(super) fn resolve(path: &Path, metadata: &Metadata) -> Option<Volume> {
    let native_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: Foundation temporaries stay within this thread's pool.
    // It is dropped after all objects created through these calls.
    let _pool = unsafe { NSAutoreleasePool::new() };
    // SAFETY: The C string stays alive during the call. Foundation
    // owns the returned URL and its filesystem representation.
    let url = unsafe {
        NSURL::fileURLWithFileSystemRepresentation_isDirectory_relativeToURL(
            NonNull::new(native_path.as_ptr().cast_mut())?,
            metadata.is_dir(),
            None,
        )
    };
    // SAFETY: These are immutable framework resource keys.
    let (root_key, uuid_key, ids_key) = unsafe {
        (
            NSURLVolumeURLKey,
            NSURLVolumeUUIDStringKey,
            NSURLVolumeSupportsPersistentIDsKey,
        )
    };
    let keys = NSArray::from_slice(&[root_key, uuid_key, ids_key]);
    let properties = url.resourceValuesForKeys_error(&keys).ok()?;
    let root_url = properties
        .objectForKey(root_key)?
        .downcast::<NSURL>()
        .ok()?;
    // SAFETY: The volume's file URL owns the nul-terminated path while
    // we copy it into a native path buffer.
    let mount_root = unsafe { CStr::from_ptr(root_url.fileSystemRepresentation().as_ptr()) };
    let mount_root = PathBuf::from(OsStr::from_bytes(mount_root.to_bytes()));
    let root = visible_root(path, metadata, &mount_root)?;
    let uuid = properties
        .objectForKey(uuid_key)
        .and_then(|value| value.downcast::<NSString>().ok())
        .map(|value| value.to_string())
        .filter(|uuid| !uuid.is_empty());
    let persistent_ids = properties
        .objectForKey(ids_key)
        .and_then(|value| value.downcast::<NSNumber>().ok())
        .is_some_and(|value| value.boolValue());
    Some(Volume {
        key: uuid.as_ref().map_or_else(
            || uncertain_key(&root, metadata.dev()),
            |uuid| format!("macos:{uuid}"),
        ),
        alternate_mount: (root != mount_root).then_some(mount_root),
        root,
        reliable: persistent_ids && uuid.is_some(),
        device: metadata.dev(),
    })
}

fn visible_root(path: &Path, metadata: &Metadata, mount_root: &Path) -> Option<PathBuf> {
    if path.starts_with(mount_root) {
        return Some(mount_root.to_path_buf());
    }
    // APFS firmlinks expose data folders like `/Users` outside the
    // volume's explicit mount path. Both names use the same relative
    // location once the visible alias is verified against the mount.
    let relative = path.strip_prefix("/").ok()?;
    let mounted = fs::symlink_metadata(mount_root.join(relative)).ok()?;
    (metadata.dev() == mounted.dev() && metadata.ino() == mounted.ino()).then(|| PathBuf::from("/"))
}
