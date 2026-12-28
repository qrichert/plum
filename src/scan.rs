//! Discover media without following links or retaining the whole walk.

use std::collections::BTreeSet;
use std::fs::{self, Metadata, ReadDir};
use std::io::{self, Read};
use std::mem;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use crate::identity::{Observation, Volume, check_directories, has_volume_id, is_link};

const BATCH_SIZE: usize = 64;
const BATCH_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Debug)]
pub struct Source {
    pub id: i64,
    pub path: PathBuf,
    pub volume: String,
    pub relative: PathBuf,
    pub object: Option<Vec<u8>>,
    pub enabled: bool,
    pub exclude: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Online,
    Uncertain,
    Offline,
    Unreadable,
    WrongVolume,
    Replaced,
    Excluded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    // These values persist in the library's review filters.
    Image = 0,
    Video = 1,
}

#[derive(Debug)]
pub enum Batch {
    Status(i64, Status),
    Files(Vec<Observation>),
    Sidecars(Vec<Observation>),
    Problem(PathBuf, String),
    Finished,
}

/// Send batches until the walk ends or the receiver returns `false`.
pub fn scan_sources(sources: &[Source], mut send: impl FnMut(Batch) -> bool) {
    let mut roots: Vec<_> = sources
        .iter()
        .filter(|source| !source.is_excluded(sources))
        .collect();
    roots.sort_by(|first, second| first.path.cmp(&second.path));

    let mut scanner = Scanner {
        roots: roots.iter().map(|source| source.path.as_path()).collect(),
        sources,
        pending: Vec::new(),
        sidecars: Vec::new(),
        last_batch: Instant::now(),
        send: &mut send,
    };
    for source in sources {
        if source.is_excluded(sources)
            && !(scanner.send)(Batch::Status(source.id, Status::Excluded))
        {
            return;
        }
    }
    for group in roots.chunk_by(|first, second| first.path == second.path) {
        if !scanner.scan_root(group) {
            return;
        }
    }
    send(Batch::Finished);
}

/// Check the enabled folder rules by path component.
pub fn selected(path: &Path, sources: &[Source]) -> bool {
    sources
        .iter()
        .any(|source| source.enabled && !source.exclude && path.starts_with(&source.path))
        && !excluded(path, sources)
}

/// Find the saved root covering an indexed path without checking disk.
pub fn known_source<'a>(file: &Observation, sources: &'a [Source]) -> Option<&'a Source> {
    if in_trash(file) || excluded(&file.path, sources) {
        return None;
    }
    sources
        .iter()
        .filter(|source| !source.exclude && file.path.starts_with(&source.path))
        .max_by_key(|source| (source.path.as_os_str().len(), source.volume == file.volume))
}

/// Check the saved root and the known file's path to it without
/// walking the tree. The file's own observation needs a separate
/// check at the point of use.
pub fn known_status(file: &Observation, sources: &[Source]) -> Status {
    let Some(source) = known_source(file, sources) else {
        return Status::Excluded;
    };
    let available = source.known_root_status();
    if !matches!(available, Status::Online | Status::Uncertain) {
        return available;
    }
    let Some(parent) = file.path.parent() else {
        return Status::Replaced;
    };
    known_file_status(file, parent, available)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Preview,
    Trash,
    TrashWithDigest,
}

/// A pinned preview bypasses the walk, so verify its most specific
/// included root just as the walker does before entering it.
pub fn can_pin(path: &Path, sources: &[Source], purpose: Purpose) -> bool {
    if home_trash(path) || excluded(path, sources) {
        return false;
    }
    let Some(source) = sources
        .iter()
        .filter(|s| s.enabled && !s.exclude && path.starts_with(&s.path))
        .max_by_key(|s| s.path.as_os_str().len())
    else {
        return false;
    };
    read_root(&source.path).is_ok_and(|(volume, root)| {
        let online = sources
            .iter()
            .any(|s| s.enabled && !s.exclude && s.path == source.path && s.allows(&root, purpose));
        if !online || volume_path_in_trash(path, &volume) {
            return false;
        }
        // A pinned file can sit on a nested mount. Check its own
        // volume without following links to its parent folders.
        path.parent().is_some_and(|parent| {
            check_directories(parent).is_ok()
                && Volume::read(path).is_ok_and(|volume| !volume_path_in_trash(path, &volume))
        })
    })
}

/// Recognize system Trash paths without reopening the observed file.
pub fn in_trash(file: &Observation) -> bool {
    home_trash(&file.path) || volume_trash(file.relative.components())
}

/// A genuine hidden image can also start with `._`. Check the
/// `AppleDouble` v2 header and space for its entry descriptors per
/// RFC 1740, Appendix B. Leave inconclusive names visible.
pub fn is_apple_double(file: &Observation) -> bool {
    // PERF: Ordinary media never needs a content read during a walk.
    if !file
        .path
        .file_name()
        .is_some_and(|name| name.as_encoded_bytes().starts_with(b"._"))
    {
        return false;
    }
    let mut header = [0; 26];
    if file
        .open_verified()
        .and_then(|mut reader| reader.read_exact(&mut header))
        .is_err()
        || header[..4] != 0x0005_1607_u32.to_be_bytes()
        || header[4..8] != 0x0002_0000_u32.to_be_bytes()
    {
        return false;
    }
    let entries = u16::from_be_bytes([header[24], header[25]]);
    entries > 0 && 26 + 12 * u64::from(entries) <= file.stamp.size
}

/// Classify a native path by its final extension.
pub fn media_kind(path: &Path) -> Option<MediaKind> {
    let extension = path.extension()?;
    match extension.to_ascii_lowercase().as_encoded_bytes() {
        b"apng" | b"avif" | b"bmp" | b"gif" | b"heic" | b"heif" | b"ico" | b"jfif" | b"jpeg"
        | b"jpg" | b"jxl" | b"pbm" | b"pgm" | b"png" | b"pnm" | b"ppm" | b"qoi" | b"svg"
        | b"tga" | b"tif" | b"tiff" | b"webp" => Some(MediaKind::Image),
        b"3g2" | b"3gp" | b"asf" | b"avi" | b"dv" | b"f4v" | b"flv" | b"m2ts" | b"m2v" | b"m4v"
        | b"mkv" | b"mov" | b"mp4" | b"mpe" | b"mpeg" | b"mpg" | b"mts" | b"ogv" | b"rm"
        | b"rmvb" | b"ts" | b"vob" | b"webm" | b"wmv" | b"y4m" => Some(MediaKind::Video),
        _ => None,
    }
}

impl Source {
    pub fn known_root_status(&self) -> Status {
        match read_root(&self.path) {
            Ok((_, root)) => self.status(&root),
            Err(error) => known_error_status(&error),
        }
    }

    fn is_excluded(&self, sources: &[Source]) -> bool {
        !self.enabled
            || self.exclude
            || home_trash(&self.path)
            || volume_trash(self.relative.components())
            || excluded(&self.path, sources)
    }

    fn allows(&self, root: &Observation, purpose: Purpose) -> bool {
        match self.status(root) {
            Status::Online => true,
            // SECURITY: A known volume can lack persistent file IDs.
            // Only a move that verifies content can use this root.
            Status::Uncertain => {
                matches!(purpose, Purpose::Preview | Purpose::TrashWithDigest)
                    && has_volume_id(&root.volume)
            }
            _ => false,
        }
    }

    fn status(&self, root: &Observation) -> Status {
        if in_trash(root) {
            Status::Excluded
        } else if self.volume != root.volume || self.relative != root.relative {
            Status::WrongVolume
        } else if self.object.is_some() && self.object != root.stamp.object {
            Status::Replaced
        } else if root.reliable {
            Status::Online
        } else {
            Status::Uncertain
        }
    }
}

struct Scanner<'a, F> {
    roots: BTreeSet<&'a Path>,
    sources: &'a [Source],
    pending: Vec<Observation>,
    sidecars: Vec<Observation>,
    last_batch: Instant,
    send: &'a mut F,
}

struct Directory {
    path: PathBuf,
    entries: ReadDir,
    volume: Rc<Volume>,
    mount: bool,
}

impl<F: FnMut(Batch) -> bool> Scanner<'_, F> {
    fn scan_root(&mut self, sources: &[&Source]) -> bool {
        let path: PathBuf = sources[0].path.components().collect();
        let (volume, root) = match read_root(&path) {
            Ok(root) => root,
            Err(error) => {
                let status = error_status(&error);
                return (status == Status::Offline || self.problem(&path, &error))
                    && sources
                        .iter()
                        .all(|source| (self.send)(Batch::Status(source.id, status)));
            }
        };
        let online = if root.reliable {
            Status::Online
        } else {
            Status::Uncertain
        };
        let mut matched = Vec::new();
        for source in sources {
            let status = source.status(&root);
            if status == online {
                matched.push(source.id);
            }
            if !(self.send)(Batch::Status(source.id, status)) {
                return false;
            }
        }
        if matched.is_empty() {
            return true;
        }

        let Some(complete) = self.walk(&path, Rc::clone(&volume)) else {
            return false;
        };
        if (!self.pending.is_empty() || !self.sidecars.is_empty()) && !self.flush() {
            return false;
        }
        let status = match recheck_volume(&path, &volume, true) {
            Ok(true)
                if root.reliable
                    && !fs::symlink_metadata(&path)
                        .and_then(|metadata| volume.observe(&path, &metadata))
                        .is_ok_and(|now| now.stamp.object == root.stamp.object) =>
            {
                Status::Replaced
            }
            Ok(true) if complete => online,
            Ok(true) => Status::Unreadable,
            Ok(false) => Status::WrongVolume,
            Err(error) => {
                if !self.problem(&path, &error) {
                    return false;
                }
                error_status(&error)
            }
        };
        matched
            .into_iter()
            .all(|id| (self.send)(Batch::Status(id, status)))
    }

    /// Walk depth-first with at most one open iterator per ancestor.
    fn walk(&mut self, path: &Path, volume: Rc<Volume>) -> Option<bool> {
        let mut directories = match Directory::open(path.to_owned(), volume, false) {
            Ok(directory) => vec![directory],
            Err(error) => return self.problem(path, &error).then_some(false),
        };
        let mut complete = true;
        while let Some(directory) = directories.last_mut() {
            // Empty batches let the receiver cancel even a walk that
            // finds no media, and small batches arrive without waiting
            // for a large directory tree to finish.
            if self.last_batch.elapsed() >= BATCH_INTERVAL && !self.flush() {
                return None;
            }
            let path = match directory.entries.next() {
                Some(Ok(entry)) => entry.path(),
                Some(Err(error)) => {
                    complete = false;
                    if !self.problem(&directory.path, &error) {
                        return None;
                    }
                    continue;
                }
                None => {
                    if directory.mount {
                        let error = match recheck_volume(&directory.path, &directory.volume, true) {
                            Ok(true) => None,
                            Ok(false) => {
                                Some(io::Error::other("Mounted volume changed during the scan"))
                            }
                            Err(error) => Some(error),
                        };
                        if let Some(error) = error {
                            complete = false;
                            if !self.problem(&directory.path, &error) {
                                return None;
                            }
                        }
                    }
                    directories.pop();
                    continue;
                }
            };
            // An explicit root checks its saved identity independently,
            // including when it sits on a mount beneath this root.
            if excluded(&path, self.sources)
                || self.roots.contains(path.as_path())
                || home_trash(&path)
                || volume_path_in_trash(&path, &directory.volume)
            {
                continue;
            }
            let result = fs::symlink_metadata(&path)
                .and_then(|metadata| self.scan_entry(&path, &metadata, &directory.volume));
            match result {
                Ok(Some(child)) => directories.push(child),
                Ok(None) => {}
                Err(error) => {
                    complete = false;
                    if !self.problem(&path, &error) {
                        return None;
                    }
                }
            }
            if self.pending.len() + self.sidecars.len() == BATCH_SIZE && !self.flush() {
                return None;
            }
        }
        Some(complete)
    }

    fn scan_entry(
        &mut self,
        path: &Path,
        metadata: &Metadata,
        parent_volume: &Rc<Volume>,
    ) -> io::Result<Option<Directory>> {
        let is_directory = metadata.is_dir();
        if is_link(metadata) || !(is_directory || metadata.is_file() && media_kind(path).is_some())
        {
            return Ok(None);
        }
        let mount = !parent_volume.contains(path, metadata);
        let volume = if mount {
            let volume = Volume::read(path)?;
            if volume_path_in_trash(path, &volume) {
                return Ok(None);
            }
            Rc::new(volume)
        } else {
            Rc::clone(parent_volume)
        };
        if mount && !volume.contains(path, metadata) {
            return Err(io::Error::other(
                "Mounted volume changed during metadata lookup",
            ));
        }
        if is_directory {
            return Directory::open(path.to_owned(), volume, mount).map(Some);
        }

        let observation = volume.observe(path, metadata)?;
        if mount && !recheck_volume(path, &volume, false)? {
            return Err(io::Error::other(
                "Mounted volume changed during metadata lookup",
            ));
        }
        if is_apple_double(&observation) {
            self.sidecars.push(observation);
        } else {
            self.pending.push(observation);
        }
        Ok(None)
    }

    fn problem(&mut self, path: &Path, error: &io::Error) -> bool {
        (self.send)(Batch::Problem(path.to_owned(), error.to_string()))
    }

    fn flush(&mut self) -> bool {
        self.last_batch = Instant::now();
        if !self.sidecars.is_empty() {
            if !(self.send)(Batch::Sidecars(mem::take(&mut self.sidecars))) {
                return false;
            }
            if self.pending.is_empty() {
                return true;
            }
        }
        (self.send)(Batch::Files(mem::take(&mut self.pending)))
    }
}

impl Directory {
    fn open(path: PathBuf, volume: Rc<Volume>, mount: bool) -> io::Result<Self> {
        let entries = fs::read_dir(&path)?;
        Ok(Self {
            path,
            entries,
            volume,
            mount,
        })
    }
}

fn excluded(path: &Path, sources: &[Source]) -> bool {
    sources
        .iter()
        .any(|source| source.enabled && source.exclude && path.starts_with(&source.path))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
static HOME_TRASH: LazyLock<Vec<PathBuf>> = LazyLock::new(|| {
    #[cfg(target_os = "linux")]
    let (parent, name) = (dirs::data_dir(), "Trash");
    #[cfg(target_os = "macos")]
    let (parent, name) = (dirs::home_dir(), ".Trash");
    let Some(parent) = parent else {
        return Vec::new();
    };
    // A symlinked home or data directory can also be scanned under its
    // physical name. Resolve the parent without opening Trash.
    let mut paths = Vec::new();
    if let Ok(physical) = fs::canonicalize(&parent)
        && physical != parent
    {
        paths.push(physical.join(name));
    }
    paths.push(parent.join(name));
    paths
});

fn home_trash(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        HOME_TRASH.iter().any(|trash| path.starts_with(trash))
    }

    #[cfg(target_os = "macos")]
    {
        // APFS exposes the data volume at both its mount and the root.
        let path = path.strip_prefix("/System/Volumes/Data").unwrap_or(path);
        HOME_TRASH.iter().any(|trash| {
            let trash = trash.strip_prefix("/System/Volumes/Data").unwrap_or(trash);
            let mut parts = path.components();
            trash.components().all(|expected| {
                parts
                    .next()
                    .is_some_and(|part| part.as_os_str().eq_ignore_ascii_case(expected.as_os_str()))
            })
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = path;
        false
    }
}

fn volume_path_in_trash(path: &Path, volume: &Volume) -> bool {
    volume.relative_components(path).is_some_and(volume_trash)
}

fn volume_trash<'a>(mut relative: impl Iterator<Item = Component<'a>>) -> bool {
    let Some(Component::Normal(first)) = relative.next() else {
        return false;
    };
    #[cfg(target_os = "linux")]
    {
        first == ".Trash"
            || first
                .as_encoded_bytes()
                .strip_prefix(b".Trash-")
                .is_some_and(|uid| !uid.is_empty() && uid.iter().all(u8::is_ascii_digit))
    }

    #[cfg(target_os = "macos")]
    {
        first.eq_ignore_ascii_case(".Trashes")
    }

    #[cfg(windows)]
    {
        first.eq_ignore_ascii_case("$Recycle.Bin")
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = first;
        false
    }
}

fn read_root(path: &Path) -> io::Result<(Rc<Volume>, Observation)> {
    let volume = read_volume(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if is_link(&metadata) || !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Folder path contains a link or a non-directory",
        ));
    }
    let root = volume.observe(path, &metadata)?;
    Ok((Rc::new(volume), root))
}

fn read_volume(path: &Path) -> io::Result<Volume> {
    check_directories(path)?;
    Volume::read(path)
}

fn recheck_volume(path: &Path, volume: &Volume, is_directory: bool) -> io::Result<bool> {
    let current = if is_directory {
        read_volume(path)?
    } else {
        Volume::read(path)?
    };
    let metadata = fs::symlink_metadata(path)?;
    if is_link(&metadata)
        || metadata.is_dir() != is_directory
        || !volume.contains(path, &metadata)
        || volume.key != current.key
        || volume.root != current.root
        || volume.reliable != current.reliable
    {
        return Ok(false);
    }
    Ok(current.observe(path, &metadata)?.relative == volume.observe(path, &metadata)?.relative)
}

fn known_file_status(file: &Observation, parent: &Path, available: Status) -> Status {
    if let Err(error) = check_directories(parent) {
        return known_error_status(&error);
    }

    // A saved root can cover children on a nested mount. Compare the
    // file's own volume so another drive at that path cannot invalidate
    // its offline evidence.
    let volume = match Volume::read(&file.path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Volume::read(parent),
        volume => volume,
    };
    match volume {
        Ok(volume) if volume_path_in_trash(&file.path, &volume) => Status::Excluded,
        Ok(volume) if volume.key == file.volume => available,
        Ok(_) => Status::WrongVolume,
        Err(error) => known_error_status(&error),
    }
}

fn known_error_status(error: &io::Error) -> Status {
    if error.kind() == io::ErrorKind::InvalidData {
        Status::Replaced
    } else {
        error_status(error)
    }
}

fn error_status(error: &io::Error) -> Status {
    if error.kind() == io::ErrorKind::NotFound {
        Status::Offline
    } else {
        Status::Unreadable
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Fixture;

    #[cfg(target_os = "linux")]
    const VOLUME_TRASH: &str = ".Trash-123";
    #[cfg(target_os = "macos")]
    const VOLUME_TRASH: &str = ".tRaShEs";
    #[cfg(windows)]
    const VOLUME_TRASH: &str = "$recycle.bin";

    #[test]
    fn image_formats_include_animated_images() {
        for extension in [
            "aPng", "avif", "bmp", "GiF", "heic", "heif", "ico", "jfif", "jpeg", "jpg", "jxl",
            "pbm", "pgm", "png", "pnm", "ppm", "qoi", "svg", "tga", "tif", "tiff", "webp",
        ] {
            let path = PathBuf::from("photo").with_extension(extension);
            assert_eq!(media_kind(&path), Some(MediaKind::Image), "{path:?}");
        }
    }

    #[test]
    fn video_formats_accept_mixed_case_extensions() {
        for extension in [
            "3g2", "3gp", "asf", "avi", "dv", "f4v", "flv", "m2ts", "m2v", "m4v", "mkv", "MoV",
            "mp4", "mpe", "mpeg", "mpg", "mts", "ogv", "rm", "rmvb", "ts", "vob", "webm", "wmv",
            "y4m",
        ] {
            let path = PathBuf::from("video").with_extension(extension);
            assert_eq!(media_kind(&path), Some(MediaKind::Video), "{path:?}");
        }
    }

    #[test]
    fn media_kind_requires_a_supported_final_extension() {
        for path in ["no-extension", ".jpg", "photo.png.txt", "album.mov/README"] {
            assert_eq!(media_kind(Path::new(path)), None, "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn media_kind_accepts_non_utf8_file_names() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let path = Path::new(OsStr::from_bytes(b"photo-\xff.JPEG"));
        assert_eq!(media_kind(path), Some(MediaKind::Image));
    }

    #[test]
    fn only_confirmed_apple_double_files_are_hidden() {
        let dir = Fixture::new();
        let hidden = directory(&dir.0, ".hidden");
        let mut header = [0; 38];
        header[..8].copy_from_slice(&[0, 5, 22, 7, 0, 2, 0, 0]);
        header[25] = 1;
        header[29] = 9;
        header[33] = 38;
        fs::write(hidden.join("._photo.jpg"), header).unwrap();
        let ordinary = hidden.join("photo.jpg");
        fs::write(&ordinary, header).unwrap();
        let real = hidden.join("._real.jpg");
        fs::write(&real, [42; 48]).unwrap();
        let truncated = hidden.join("._short.jpg");
        fs::write(&truncated, &header[..26]).unwrap();
        let batches = scan(&[source(1, &dir.0)]);
        assert_eq!(
            files(&batches),
            [real.as_path(), truncated.as_path(), ordinary.as_path()]
        );
    }

    #[test]
    fn enabled_exclusions_match_components_at_any_depth() {
        let folder = Fixture::new();
        let trip = directory(&folder.0, "2026/Trip");
        let mut sources = [source(1, &folder.0), source(2, &trip)];
        sources[1].exclude = true;

        assert!(!selected(&trip.join("camera/a.jpg"), &sources));
        assert!(selected(&folder.0.join("2026/Trip 2/a.jpg"), &sources));
        sources[1].enabled = false;
        assert!(selected(&trip.join("camera/a.jpg"), &sources));
    }

    #[test]
    fn overlapping_includes_scan_media_once_and_skip_exclusions() {
        let folder = Fixture::new();
        let trip = directory(&folder.0, "Trip");
        let hidden = directory(&folder.0, "Trip/raw/private");
        let first = file(&folder.0, "photo.JPEG");
        let second = file(&folder.0, "Trip/video.MoV");
        file(&folder.0, "Trip/raw/private/photo.png");
        file(&folder.0, "Trip/notes.txt");
        directory(&folder.0, "Trip/name.mp4");
        let mut sources = [source(1, &folder.0), source(2, &trip), source(3, &hidden)];
        sources[2].exclude = true;

        let batches = scan(&sources);
        assert_eq!(files(&batches), [second.as_path(), first.as_path()]);
        assert!(matches!(batches.last(), Some(Batch::Finished)));
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_volume_walk_prunes_system_trash_and_keeps_similarly_named_albums() {
        let folder = Fixture::new();
        let trash = directory(&folder.0, VOLUME_TRASH);
        file(&trash, "discarded.jpg");
        let album = directory(&folder.0, "Trash");
        let nested = directory(&album, VOLUME_TRASH);
        let kept = file(&nested, "kept.jpg");
        let mut volume = Volume::read(&folder.0).unwrap();
        volume.root = folder.0.clone();
        let mut batches = Vec::new();
        let mut send = |batch| {
            batches.push(batch);
            true
        };
        let mut scanner = Scanner {
            roots: BTreeSet::new(),
            sources: &[],
            pending: Vec::new(),
            sidecars: Vec::new(),
            last_batch: Instant::now(),
            send: &mut send,
        };

        assert_eq!(scanner.walk(&folder.0, Rc::new(volume)), Some(true));
        assert!(scanner.flush());
        assert_eq!(files(&batches), [kept.as_path()]);
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_saved_root_inside_volume_trash_is_excluded() {
        let folder = Fixture::new();
        let nested = directory(&folder.0, &format!("{VOLUME_TRASH}/nested"));
        let mut saved = source(1, &nested);
        saved.relative = Path::new(VOLUME_TRASH).join("nested");
        file(&nested, "discarded.jpg");

        assert!(matches!(
            scan(&[saved]).as_slice(),
            [Batch::Status(1, Status::Excluded), Batch::Finished]
        ));
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_known_trash_file_is_excluded_even_under_a_saved_root() {
        let folder = Fixture::new();
        let photo = file(&folder.0, "discarded.jpg");
        let mut observed = Observation::read(&photo).unwrap();
        observed.relative = Path::new(VOLUME_TRASH).join("discarded.jpg");
        let sources = [source(1, &folder.0)];

        assert!(known_source(&observed, &sources).is_none());
        assert_eq!(known_status(&observed, &sources), Status::Excluded);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_volume_trash_names_match_the_shared_and_numeric_user_directories() {
        assert!(volume_trash(Path::new(".Trash/123/files").components()));
        assert!(volume_trash(Path::new(".Trash-123/files").components()));
        assert!(!volume_trash(Path::new(".Trash-/files").components()));
        assert!(!volume_trash(Path::new(".Trash-album/files").components()));
    }

    #[test]
    fn duplicate_paths_scan_only_the_matching_volume() {
        let folder = Fixture::new();
        let photo = file(&folder.0, "photo.png");
        let mut sources = [source(1, &folder.0), source(2, &folder.0)];
        sources[0].volume.push_str("-other-volume");

        let batches = scan(&sources);
        assert!(
            batches
                .iter()
                .any(|batch| matches!(batch, Batch::Status(1, Status::WrongVolume)))
        );
        assert_eq!(files(&batches), [photo.as_path()]);
    }

    #[test]
    fn missing_root_is_offline() {
        let folder = Fixture::new();
        let missing = directory(&folder.0, "missing");
        let source = source(1, &missing);
        fs::remove_dir(&missing).unwrap();

        let batches = scan(&[source]);
        assert!(matches!(
            batches.as_slice(),
            [Batch::Status(1, Status::Offline), Batch::Finished]
        ));
    }

    #[test]
    fn a_file_in_place_of_a_folder_is_unreadable() {
        let folder = Fixture::new();
        let missing = directory(&folder.0, "missing");
        let source = source(1, &missing);
        fs::remove_dir(&missing).unwrap();
        file(&folder.0, "missing");

        let batches = scan(&[source]);
        assert!(
            matches!(batches.as_slice(), [Batch::Problem(path, _), Batch::Status(1, Status::Unreadable), Batch::Finished] if path == &missing)
        );
    }

    #[cfg(unix)]
    #[test]
    fn scanner_does_not_follow_links_to_files_or_folders() {
        let folder = Fixture::new();
        let photo = file(&folder.0, "photo.png");
        std::os::unix::fs::symlink(&photo, folder.0.join("copy.png")).unwrap();
        std::os::unix::fs::symlink(&folder.0, folder.0.join("cycle")).unwrap();

        let batches = scan(&[source(1, &folder.0)]);
        assert_eq!(files(&batches), [photo.as_path()]);
        assert!(matches!(batches.last(), Some(Batch::Finished)));
    }

    #[test]
    fn cancellation_stops_delivery_after_the_rejected_batch() {
        let folder = Fixture::new();
        for number in 0..=BATCH_SIZE {
            file(&folder.0, &format!("{number}.jpeg"));
        }
        let mut cancelled = false;
        scan_sources(&[source(1, &folder.0)], |batch| {
            assert!(!cancelled);
            assert!(!matches!(batch, Batch::Finished));
            if let Batch::Files(observations) = batch {
                assert!(observations.len() <= BATCH_SIZE);
                cancelled = !observations.is_empty();
            }
            !cancelled
        });
        assert!(cancelled);
    }

    #[test]
    fn disabled_include_finishes_without_walking() {
        let folder = Fixture::new();
        file(&folder.0, "photo.png");
        let mut source = source(1, &folder.0);
        source.enabled = false;

        let batches = scan(&[source]);
        assert!(matches!(
            batches.as_slice(),
            [Batch::Status(1, Status::Excluded), Batch::Finished]
        ));
    }

    #[test]
    fn portable_drive_allows_preview_and_digest_checked_trash_only_on_the_original_volume() {
        let dir = Fixture::new();
        let mut source = source(1, &dir.0);
        let mut root = read_root(&dir.0).unwrap().1;
        root.volume = "macos:portable".into();
        root.reliable = false;
        source.volume.clone_from(&root.volume);
        source.object = None;
        assert!(source.allows(&root, Purpose::Preview));
        assert!(!source.allows(&root, Purpose::Trash));
        assert!(source.allows(&root, Purpose::TrashWithDigest));
        root.volume = "macos:another".into();
        assert!(!source.allows(&root, Purpose::Preview));
        assert!(!source.allows(&root, Purpose::TrashWithDigest));
        root.volume = "unverified:1:mount".into();
        source.volume.clone_from(&root.volume);
        assert!(!source.allows(&root, Purpose::Preview));
        assert!(!source.allows(&root, Purpose::TrashWithDigest));
    }

    #[test]
    fn known_file_under_an_unchecked_root_remains_available() {
        let folder = Fixture::new();
        let photo = Observation::read(&file(&folder.0, "photo.png")).unwrap();
        let mut source = source(1, &folder.0);
        source.enabled = false;
        let sources = [source];

        assert!(!selected(&photo.path, &sources));
        assert_eq!(known_source(&photo, &sources).unwrap().id, 1);
        assert!(matches!(
            known_status(&photo, &sources),
            Status::Online | Status::Uncertain
        ));
    }

    #[test]
    fn known_file_lookup_honors_exclusion_before_choosing_an_include() {
        let folder = Fixture::new();
        let trip = directory(&folder.0, "trip");
        let photo = Observation::read(&file(&trip, "photo.png")).unwrap();
        let mut sources = [source(1, &folder.0), source(2, &trip)];
        sources[1].exclude = true;

        assert!(known_source(&photo, &sources).is_none());
        assert_eq!(known_status(&photo, &sources), Status::Excluded);
        sources[1].enabled = false;
        assert_eq!(known_source(&photo, &sources).unwrap().id, 1);
    }

    #[test]
    fn known_file_availability_requires_the_saved_volume() {
        let folder = Fixture::new();
        let photo = Observation::read(&file(&folder.0, "photo.png")).unwrap();
        let mut sources = [source(1, &folder.0), source(2, &folder.0)];
        sources[0].volume.push_str("-other-volume");
        let offline_photo = Observation {
            volume: sources[0].volume.clone(),
            ..photo.clone()
        };

        assert_eq!(known_status(&photo, &sources[..1]), Status::WrongVolume);
        assert_eq!(known_status(&offline_photo, &sources), Status::WrongVolume);
        assert!(matches!(
            known_status(&photo, &sources),
            Status::Online | Status::Uncertain
        ));
    }

    #[test]
    fn known_file_availability_requires_the_saved_directory_object() {
        let folder = Fixture::new();
        let photo = Observation::read(&file(&folder.0, "photo.png")).unwrap();
        let mut source = source(1, &folder.0);
        source.object = Some(vec![1]);

        assert_eq!(known_status(&photo, &[source]), Status::Replaced);
    }

    #[cfg(unix)]
    #[test]
    fn known_file_check_refuses_an_ancestor_replaced_by_a_link() {
        let folder = Fixture::new();
        let trip = directory(&folder.0, "trip");
        let photo = Observation::read(&file(&trip, "photo.png")).unwrap();
        let source = source(1, &folder.0);
        let other = folder.0.join("renamed");
        fs::rename(&trip, &other).unwrap();
        std::os::unix::fs::symlink(&other, &trip).unwrap();

        assert_eq!(known_status(&photo, &[source]), Status::Replaced);
    }

    fn scan(sources: &[Source]) -> Vec<Batch> {
        let mut batches = Vec::new();
        scan_sources(sources, |batch| {
            batches.push(batch);
            true
        });
        batches
    }

    fn files(batches: &[Batch]) -> Vec<&Path> {
        let mut paths: Vec<_> = batches
            .iter()
            .filter_map(|batch| match batch {
                Batch::Files(observations) => Some(observations),
                _ => None,
            })
            .flatten()
            .map(|observation| observation.path.as_path())
            .collect();
        paths.sort_unstable();
        paths
    }

    fn source(id: i64, path: &Path) -> Source {
        let metadata = fs::symlink_metadata(path).unwrap();
        let root = Volume::read(path)
            .unwrap()
            .observe(path, &metadata)
            .unwrap();
        Source {
            id,
            volume: root.volume,
            relative: root.relative,
            object: root.stamp.object,
            path: root.path,
            enabled: true,
            exclude: false,
        }
    }

    fn directory(folder: &Path, name: &str) -> PathBuf {
        let path = folder.join(name);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn file(folder: &Path, name: &str) -> PathBuf {
        let path = folder.join(name);
        fs::write(&path, b"fixture").unwrap();
        path
    }
}
