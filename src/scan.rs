//! Discover media without following links or retaining the whole walk.

use std::collections::BTreeSet;
use std::fs::{self, Metadata, ReadDir};
use std::io;
use std::mem;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::identity::{Observation, Volume, is_link};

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

#[derive(Debug)]
pub enum Batch {
    Status(i64, Status),
    Files(Vec<Observation>),
    Problem(PathBuf, String),
    Finished,
}

/// Send batches until the walk ends or the receiver returns `false`.
pub fn scan_sources(sources: &[Source], mut send: impl FnMut(Batch) -> bool) {
    let mut roots: Vec<_> = sources
        .iter()
        .filter(|source| source.enabled && !source.exclude && !excluded(&source.path, sources))
        .collect();
    roots.sort_by(|first, second| first.path.cmp(&second.path));

    let mut scanner = Scanner {
        roots: roots.iter().map(|source| source.path.as_path()).collect(),
        sources,
        pending: Vec::new(),
        last_batch: Instant::now(),
        send: &mut send,
    };
    for source in sources {
        if (!source.enabled || source.exclude || excluded(&source.path, sources))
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

/// A pinned preview bypasses the walk, so verify its most specific
/// included root just as the walker does before entering it.
pub fn can_pin(path: &Path, sources: &[Source]) -> bool {
    if excluded(path, sources) {
        return false;
    }
    let Some(source) = sources
        .iter()
        .filter(|s| s.enabled && !s.exclude && path.starts_with(&s.path))
        .max_by_key(|s| s.path.as_os_str().len())
    else {
        return false;
    };
    read_root(&source.path).is_ok_and(|(_, root)| {
        sources.iter().any(|s| {
            s.enabled && !s.exclude && s.path == source.path && s.status(&root) == Status::Online
        })
    })
}

impl Source {
    fn status(&self, root: &Observation) -> Status {
        if self.volume != root.volume || self.relative != root.relative {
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
        if !self.pending.is_empty() && !self.flush() {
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
            if excluded(&path, self.sources) || self.roots.contains(path.as_path()) {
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
            if self.pending.len() == BATCH_SIZE && !self.flush() {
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
        if is_link(metadata) || !(is_directory || metadata.is_file() && is_media(path)) {
            return Ok(None);
        }
        let mount = !parent_volume.contains(path, metadata);
        let volume = if mount {
            Rc::new(Volume::read(path)?)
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
        self.pending.push(observation);
        Ok(None)
    }

    fn problem(&mut self, path: &Path, error: &io::Error) -> bool {
        (self.send)(Batch::Problem(path.to_owned(), error.to_string()))
    }

    fn flush(&mut self) -> bool {
        self.last_batch = Instant::now();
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

fn read_root(path: &Path) -> io::Result<(Rc<Volume>, Observation)> {
    let volume = read_volume(path)?;
    let root = volume.observe(path, &fs::symlink_metadata(path)?)?;
    Ok((Rc::new(volume), root))
}

fn read_volume(path: &Path) -> io::Result<Volume> {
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
    // Check an ancestor before using it to access its children.
    for ancestor in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        #[cfg(windows)]
        if matches!(ancestor.components().next(), Some(Component::Prefix(_)))
            && ancestor.components().count() == 1
        {
            continue;
        }
        let metadata = fs::symlink_metadata(ancestor)?;
        if is_link(&metadata) || !metadata.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Folder path contains a link or a non-directory",
            ));
        }
    }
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

fn error_status(error: &io::Error) -> Status {
    if error.kind() == io::ErrorKind::NotFound {
        Status::Offline
    } else {
        Status::Unreadable
    }
}

fn is_media(path: &Path) -> bool {
    let Some(extension) = path.extension() else {
        return false;
    };
    matches!(
        extension.to_ascii_lowercase().as_encoded_bytes(),
        b"apng"
            | b"avif"
            | b"bmp"
            | b"gif"
            | b"heic"
            | b"heif"
            | b"ico"
            | b"jfif"
            | b"jpeg"
            | b"jpg"
            | b"jxl"
            | b"pbm"
            | b"pgm"
            | b"png"
            | b"pnm"
            | b"ppm"
            | b"qoi"
            | b"svg"
            | b"tga"
            | b"tif"
            | b"tiff"
            | b"webp"
            | b"3g2"
            | b"3gp"
            | b"asf"
            | b"avi"
            | b"dv"
            | b"f4v"
            | b"flv"
            | b"m2ts"
            | b"m2v"
            | b"m4v"
            | b"mkv"
            | b"mov"
            | b"mp4"
            | b"mpe"
            | b"mpeg"
            | b"mpg"
            | b"mts"
            | b"ogv"
            | b"rm"
            | b"rmvb"
            | b"ts"
            | b"vob"
            | b"webm"
            | b"wmv"
            | b"y4m"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Fixture;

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
