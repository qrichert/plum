//! Observe file revisions and keep filesystem locations lossless.

use std::fs::{self, File, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(windows)]
use std::os::windows::ffi::{OsStrExt, OsStringExt};
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[derive(Clone, Debug)]
pub struct Volume {
    pub key: String,
    pub root: PathBuf,
    pub reliable: bool,
    #[cfg(unix)]
    device: u64,
    #[cfg(target_os = "linux")]
    filesystem_root: PathBuf,
    #[cfg(target_os = "linux")]
    nested_mounts: std::collections::HashSet<PathBuf>,
    #[cfg(target_os = "macos")]
    alternate_mount: Option<PathBuf>,
    #[cfg(windows)]
    serial: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Observation {
    pub path: PathBuf,
    pub relative: PathBuf,
    pub volume: String,
    pub reliable: bool,
    pub stamp: Stamp,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Stamp {
    pub object: Option<Vec<u8>>,
    pub size: u64,
    pub modified: Option<i64>,
    pub created: Option<i64>,
    pub changed: Option<i64>,
    pub links: Option<u64>,
}

impl Observation {
    pub fn read(path: &Path) -> io::Result<Self> {
        let (volume, metadata) = file_location(path)?;
        volume.observe(path, &metadata)
    }

    /// Reuse review state only on a known volume and only after an
    /// exact match, including path and all metadata. A drive without
    /// persistent IDs could reuse a number for an indistinguishable
    /// replacement. Its marks are reversible and never authorize Trash.
    pub fn can_resume_exact_match(&self) -> bool {
        self.reliable
            || (has_volume_id(&self.volume)
                && self.stamp.object.is_some()
                && self.stamp.modified.is_some()
                && self.stamp.created.is_some()
                && self.stamp.changed.is_some()
                && self.stamp.links.is_some())
    }

    pub fn open_verified(&self) -> io::Result<File> {
        let volume = self.verify_path()?;
        #[cfg(unix)]
        let file = File::open(&self.path)?;
        #[cfg(windows)]
        let file = windows::open_file(&self.path)?;
        // SECURITY: Verify the actual handle before reading any bytes.
        self.require_match(&volume.observe_file(&self.path, &file)?)?;
        Ok(file)
    }

    pub fn verify_open(&self, file: &File) -> io::Result<()> {
        let volume = self.verify_path()?;
        self.require_match(&volume.observe_file(&self.path, file)?)
    }

    fn verify_path(&self) -> io::Result<Volume> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| changed_file("expected a file with a parent folder"))?;
        check_directories(parent)?;
        let (volume, metadata) = file_location(&self.path)?;
        if volume.key != self.volume {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "observed volume is unavailable",
            ));
        }
        self.require_match(&volume.observe(&self.path, &metadata)?)?;
        Ok(volume)
    }

    fn require_match(&self, current: &Self) -> io::Result<()> {
        if self != current {
            return Err(changed_file("file observation changed"));
        }
        Ok(())
    }
}

impl Volume {
    pub fn read(path: &Path) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an absolute path",
            ));
        }
        let metadata = fs::symlink_metadata(path)?;
        if is_link(&metadata) {
            return Err(changed_file("cannot resolve a volume through a link"));
        }

        #[cfg(target_os = "linux")]
        if let Some(volume) = linux::resolve(path, &metadata) {
            return Ok(volume);
        }
        #[cfg(target_os = "macos")]
        if let Some(volume) = macos::resolve(path, &metadata) {
            return Ok(volume);
        }
        #[cfg(unix)]
        {
            Ok(Self::device_only(path, &metadata))
        }
        #[cfg(windows)]
        windows::resolve(path)
    }

    pub fn contains(&self, path: &Path, metadata: &Metadata) -> bool {
        if !path.starts_with(&self.root) {
            return false;
        }
        #[cfg(unix)]
        if metadata.dev() != self.device {
            return false;
        }
        #[cfg(target_os = "macos")]
        if self
            .alternate_mount
            .as_ref()
            .is_some_and(|mount| path.starts_with(mount))
        {
            return false;
        }
        #[cfg(target_os = "linux")]
        if !self.nested_mounts.is_empty()
            && path
                .ancestors()
                .take_while(|ancestor| *ancestor != self.root)
                .any(|ancestor| self.nested_mounts.contains(ancestor))
        {
            return false;
        }
        #[cfg(windows)]
        let _ = metadata;
        true
    }

    pub fn observe(&self, path: &Path, metadata: &Metadata) -> io::Result<Observation> {
        if is_link(metadata) || !(metadata.is_file() || metadata.is_dir()) {
            return Err(changed_file("expected a regular file or directory"));
        }
        self.check_membership(path, metadata)?;

        #[cfg(unix)]
        let stamp = unix_stamp(metadata);
        #[cfg(windows)]
        let stamp = windows::observe(path, metadata, self.serial)?;

        Ok(self.observation(path, stamp))
    }

    pub fn relative_components<'a>(
        &'a self,
        path: &'a Path,
    ) -> Option<impl Iterator<Item = Component<'a>>> {
        let relative = path.strip_prefix(&self.root).ok()?.components();
        #[cfg(target_os = "linux")]
        let relative = self.filesystem_root.components().chain(relative);
        Some(relative)
    }

    fn observe_file(&self, path: &Path, file: &File) -> io::Result<Observation> {
        let metadata = file.metadata()?;
        require_file(&metadata)?;
        self.check_membership(path, &metadata)?;

        #[cfg(unix)]
        let stamp = unix_stamp(&metadata);
        #[cfg(windows)]
        let stamp = windows::observe_file(path, file, &metadata, self)?;

        Ok(self.observation(path, stamp))
    }

    fn check_membership(&self, path: &Path, metadata: &Metadata) -> io::Result<()> {
        if !self.contains(path, metadata) {
            return Err(changed_file("path left the observed volume"));
        }
        Ok(())
    }

    fn observation(&self, path: &Path, stamp: Stamp) -> Observation {
        let relative = path.strip_prefix(&self.root).expect("volume contains path");
        #[cfg(target_os = "linux")]
        let relative = self.filesystem_root.join(relative);
        #[cfg(not(target_os = "linux"))]
        let relative = relative.to_path_buf();

        Observation {
            path: path.to_path_buf(),
            relative,
            volume: self.key.clone(),
            reliable: self.reliable && stamp.object.is_some(),
            stamp,
        }
    }

    #[cfg(unix)]
    fn device_only(path: &Path, metadata: &Metadata) -> Self {
        let device = metadata.dev();
        let root = path
            .ancestors()
            .skip(1)
            .take_while(|ancestor| fs::metadata(ancestor).is_ok_and(|entry| entry.dev() == device))
            .last()
            .unwrap_or(path)
            .to_path_buf();
        Self {
            key: uncertain_key(&root, device),
            root,
            reliable: false,
            device,
            #[cfg(target_os = "linux")]
            filesystem_root: PathBuf::new(),
            #[cfg(target_os = "linux")]
            nested_mounts: Default::default(),
            #[cfg(target_os = "macos")]
            alternate_mount: None,
        }
    }
}

/// Compare metadata within a verified volume. The caller must establish
/// that the old name is gone before asking about a move.
pub fn classify_change(old: &Stamp, new: &Stamp, moved: bool) -> bool {
    if old.object.is_none()
        || old.object != new.object
        || old.size != new.size
        || old.modified.is_none()
        || old.modified != new.modified
        || old.created != new.created
    {
        return false;
    }
    if moved {
        // A rename can update change time. Require creation time to
        // rule out reuse of the ID, and leave linked names independent.
        return old.created.is_some() && old.links == Some(1) && new.links == Some(1);
    }
    // A platform may supply creation time without change time. Require
    // at least one of them so a bare ID and mtime cannot confirm reuse.
    old.changed == new.changed && (old.changed.is_some() || old.created.is_some())
}

pub fn encode(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(windows)]
    path.as_os_str()
        .encode_wide()
        .flat_map(u16::to_le_bytes)
        .collect()
}

pub fn decode(bytes: Vec<u8>) -> PathBuf {
    #[cfg(unix)]
    {
        std::ffi::OsString::from_vec(bytes).into()
    }
    #[cfg(windows)]
    {
        let units: Vec<_> = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        std::ffi::OsString::from_wide(&units).into()
    }
}

pub fn is_link(metadata: &Metadata) -> bool {
    #[cfg(unix)]
    {
        metadata.is_symlink()
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
}

pub fn check_directories(path: &Path) -> io::Result<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| component == Component::ParentDir)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected an absolute folder path",
        ));
    }
    // SECURITY: Check ancestors before accessing their children.
    for ancestor in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        #[cfg(windows)]
        if matches!(ancestor.components().next(), Some(Component::Prefix(_)))
            && ancestor.components().count() == 1
        {
            continue;
        }
        let metadata = fs::symlink_metadata(ancestor)?;
        if is_link(&metadata) || !metadata.is_dir() {
            return Err(changed_file(
                "folder path contains a link or a non-directory",
            ));
        }
    }
    Ok(())
}

fn file_location(path: &Path) -> io::Result<(Volume, Metadata)> {
    require_file(&fs::symlink_metadata(path)?)?;
    let volume = Volume::read(path)?;
    // Recheck the name after resolving its volume.
    let metadata = fs::symlink_metadata(path)?;
    require_file(&metadata)?;
    Ok((volume, metadata))
}

fn require_file(metadata: &Metadata) -> io::Result<()> {
    if is_link(metadata) || !metadata.is_file() {
        return Err(changed_file("expected a regular file"));
    }
    Ok(())
}

fn changed_file(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// A device number or mount path alone can refer to another drive.
pub fn has_volume_id(key: &str) -> bool {
    key.starts_with("macos:") || key.starts_with("windows:") || key.starts_with("linux:")
}

fn uncertain_key(root: &Path, device: u64) -> String {
    use std::fmt::Write as _;

    let mut key = format!("unverified:{device}:");
    for byte in encode(root) {
        write!(key, "{byte:02x}").expect("writing to a string cannot fail");
    }
    key
}

#[cfg(unix)]
fn unix_stamp(metadata: &Metadata) -> Stamp {
    Stamp {
        object: (metadata.ino() != 0).then(|| metadata.ino().to_le_bytes().to_vec()),
        size: metadata.len(),
        modified: unix_time(metadata.mtime(), metadata.mtime_nsec()),
        created: metadata.created().ok().and_then(system_time),
        changed: unix_time(metadata.ctime(), metadata.ctime_nsec()),
        links: Some(metadata.nlink()),
    }
}

fn system_time(time: SystemTime) -> Option<i64> {
    let nanoseconds = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i128::try_from(duration.as_nanos()).ok()?,
        Err(error) => -i128::try_from(error.duration().as_nanos()).ok()?,
    };
    i64::try_from(nanoseconds).ok()
}

#[cfg(unix)]
fn unix_time(seconds: i64, nanoseconds: i64) -> Option<i64> {
    i64::try_from(i128::from(seconds) * 1_000_000_000 + i128::from(nanoseconds)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Fixture;

    fn stamp() -> Stamp {
        Stamp {
            object: Some(vec![1]),
            size: 12,
            modified: Some(34),
            created: Some(56),
            changed: Some(78),
            links: Some(1),
        }
    }

    #[test]
    fn unchanged_revision_keeps_identity() {
        let old = stamp();
        assert!(classify_change(&old, &old, false));
    }

    #[test]
    fn creation_time_can_verify_an_id_when_change_time_is_unavailable() {
        let old = Stamp {
            changed: None,
            ..stamp()
        };
        assert!(classify_change(&old, &old, false));
    }

    #[test]
    fn different_object_is_a_replacement_with_the_same_size_and_mtime() {
        let old = stamp();
        let new = Stamp {
            object: Some(vec![2]),
            ..old.clone()
        };
        assert!(!classify_change(&old, &new, false));
    }

    #[test]
    fn different_birth_time_is_reuse_of_an_object_id() {
        let old = stamp();
        let new = Stamp {
            created: Some(90),
            ..old.clone()
        };
        assert!(!classify_change(&old, &new, false));
    }

    #[test]
    fn ctime_detects_an_in_place_change_with_restored_mtime() {
        let old = stamp();
        let new = Stamp {
            changed: Some(90),
            ..old.clone()
        };
        assert!(!classify_change(&old, &new, false));
    }

    #[test]
    fn confirmed_move_allows_ctime_to_change() {
        let old = stamp();
        let new = Stamp {
            changed: Some(90),
            ..old.clone()
        };
        assert!(classify_change(&old, &new, true));
    }

    #[test]
    fn hard_links_cannot_be_inferred_to_be_moves() {
        let old = stamp();
        let new = Stamp {
            links: Some(2),
            ..old.clone()
        };
        assert!(!classify_change(&old, &new, true));
    }

    #[test]
    fn unknown_creation_time_cannot_confirm_a_move() {
        let old = Stamp {
            created: None,
            ..stamp()
        };
        assert!(!classify_change(&old, &old, true));
    }

    #[test]
    fn missing_ids_do_not_establish_continuity() {
        let old = Stamp {
            object: None,
            ..stamp()
        };
        assert!(!classify_change(&old, &old, false));
    }

    #[test]
    fn temporary_files_can_be_observed() {
        let path = std::env::temp_dir().join(format!(
            "plum-identity-{}-{}",
            std::process::id(),
            UNIX_EPOCH.elapsed().unwrap().as_nanos(),
        ));
        let file = fs::File::create_new(&path).unwrap();
        file.set_len(11).unwrap();
        drop(file);
        let observed = Observation::read(&path);
        fs::remove_file(&path).unwrap();

        let observation = observed.unwrap();
        assert_eq!(observation.path, path);
        assert!(observation.relative.ends_with(path.file_name().unwrap()));
        assert_eq!(observation.stamp.size, 11);
    }

    #[test]
    fn a_valid_name_does_not_verify_a_different_open_handle() {
        let folder = Fixture::new();
        let expected = folder.0.join("expected.jpg");
        let other = folder.0.join("other.jpg");
        fs::write(&expected, b"photo").unwrap();
        fs::write(&other, b"photo").unwrap();
        let observed = Observation::read(&expected).unwrap();
        let error = observed
            .verify_open(&File::open(other).unwrap())
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_rejected_even_when_it_names_the_expected_file() {
        let folder = Fixture::new();
        let path = folder.0.join("photo.jpg");
        let new_name = folder.0.join("renamed.jpg");
        fs::write(&path, b"photo").unwrap();
        let observed = Observation::read(&path).unwrap();
        fs::rename(&path, &new_name).unwrap();
        std::os::unix::fs::symlink(&new_name, &path).unwrap();
        let error = observed.open_verified().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn native_paths_round_trip_losslessly() {
        #[cfg(unix)]
        let native = std::ffi::OsString::from_vec(vec![b'a', b'/', 0xFF]);
        #[cfg(windows)]
        let native = std::ffi::OsString::from_wide(&[97, 92, 0xD800]);

        let path = PathBuf::from(native);
        assert_eq!(decode(encode(&path)), path);
    }
}
