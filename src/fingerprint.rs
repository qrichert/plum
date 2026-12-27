//! Read fingerprints for a single observed file revision.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

use crate::identity::Observation;

// PERF: Read in 256 KiB chunks. Sample past the common header
// without requiring a second seek during a full read.
const CHUNK_SIZE: usize = 256 * 1024;
const SAMPLE_OFFSET: usize = 64 * 1024;
const SAMPLE_END: usize = SAMPLE_OFFSET + 16 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Sample,
    Full,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Fingerprint {
    pub sample: [u8; 16],
    pub digest: Option<[u8; 32]>,
}

pub struct Reader {
    buffer: Vec<u8>,
}

impl Reader {
    pub fn new() -> Self {
        Self {
            buffer: vec![0; CHUNK_SIZE],
        }
    }

    /// Check the same path and handle on both sides of every read job.
    pub fn read(
        &mut self,
        expected: &Observation,
        mode: Mode,
        mut before_read: impl FnMut(usize) -> io::Result<()>,
    ) -> io::Result<Fingerprint> {
        let mut file = expected.open_verified()?;
        let size = expected.stamp.size;
        let result = if mode == Mode::Sample && size > SAMPLE_END as u64 {
            file.seek(SeekFrom::Start(SAMPLE_OFFSET as u64))?;
            let bytes = &mut self.buffer[SAMPLE_OFFSET..SAMPLE_END];
            before_read(bytes.len())?;
            read_chunk(&mut file, bytes)?;
            Fingerprint {
                sample: prefix(&blake3::hash(bytes)),
                digest: None,
            }
        } else {
            self.full(&mut file, size, &mut before_read)?
        };
        expected.verify_open(&file)?;
        Ok(result)
    }

    fn full(
        &mut self,
        file: &mut File,
        size: u64,
        before_read: &mut impl FnMut(usize) -> io::Result<()>,
    ) -> io::Result<Fingerprint> {
        let mut digest = blake3::Hasher::new();
        let mut sample = None;
        let mut remaining = size;
        while remaining > 0 {
            let length = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(CHUNK_SIZE);
            before_read(length)?;
            let chunk = &mut self.buffer[..length];
            read_chunk(file, chunk)?;
            digest.update(chunk);
            if remaining == size && size > SAMPLE_END as u64 {
                sample = Some(prefix(&blake3::hash(&chunk[SAMPLE_OFFSET..SAMPLE_END])));
            }
            remaining -= length as u64;
        }
        before_read(1)?;
        if file.read(&mut [0])? != 0 {
            return Err(length_changed());
        }
        let digest = digest.finalize();
        Ok(Fingerprint {
            sample: sample.unwrap_or_else(|| prefix(&digest)),
            digest: Some(*digest.as_bytes()),
        })
    }
}

fn read_chunk(file: &mut File, bytes: &mut [u8]) -> io::Result<()> {
    match file.read_exact(bytes) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Err(length_changed()),
        result => result,
    }
}

fn prefix(hash: &blake3::Hash) -> [u8; 16] {
    hash.as_bytes()[..16].try_into().expect("16-byte prefix")
}

fn length_changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "file length changed during read",
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::test_support::Fixture;

    #[test]
    fn sample_completes_empty_and_short_files_through_the_boundary() {
        let folder = Fixture::new();
        for size in [0, 7, SAMPLE_END] {
            let bytes = vec![12; size];
            let file = observe(&folder, &bytes);
            let fingerprint = Reader::new().read(&file, Mode::Sample, |_| Ok(())).unwrap();
            let hash = blake3::hash(&bytes);
            assert_eq!(fingerprint.digest, Some(*hash.as_bytes()));
            assert_eq!(fingerprint.sample, prefix(&hash));
        }
    }

    #[test]
    fn large_sample_uses_only_the_window_after_the_header() {
        let folder = Fixture::new();
        let mut bytes = vec![7; SAMPLE_END + 1];
        bytes[SAMPLE_OFFSET..SAMPLE_END].fill(42);
        let file = observe(&folder, &bytes);
        let mut requested = 0;
        let fingerprint = Reader::new()
            .read(&file, Mode::Sample, |length| {
                requested += length;
                Ok(())
            })
            .unwrap();
        assert_eq!(requested, SAMPLE_END - SAMPLE_OFFSET);
        assert_eq!(
            fingerprint.sample,
            prefix(&blake3::hash(&[42; SAMPLE_END - SAMPLE_OFFSET]))
        );
        assert_eq!(fingerprint.digest, None);
    }

    #[test]
    fn streamed_full_hash_matches_one_shot_with_bounded_reads() {
        let folder = Fixture::new();
        let bytes = vec![37; 2 * CHUNK_SIZE + 11];
        let file = observe(&folder, &bytes);
        let mut requested = 0;
        let fingerprint = Reader::new()
            .read(&file, Mode::Full, |length| {
                assert!(length > 0 && length <= CHUNK_SIZE);
                requested += length;
                Ok(())
            })
            .unwrap();
        assert!(requested > bytes.len());
        assert_eq!(fingerprint.digest, Some(*blake3::hash(&bytes).as_bytes()));
        assert_eq!(
            fingerprint.sample,
            Reader::new()
                .read(&file, Mode::Sample, |_| Ok(()))
                .unwrap()
                .sample
        );
    }

    #[test]
    fn same_header_and_sample_can_have_different_full_digests() {
        let first = Fixture::new();
        let second = Fixture::new();
        let mut bytes = vec![0; SAMPLE_END + 1];
        let a = observe(&first, &bytes);
        bytes[SAMPLE_END] = 1;
        let b = observe(&second, &bytes);
        let a = Reader::new().read(&a, Mode::Full, |_| Ok(())).unwrap();
        let b = Reader::new().read(&b, Mode::Full, |_| Ok(())).unwrap();
        assert_eq!(a.sample, b.sample);
        assert_ne!(a.digest, b.digest);
    }

    #[test]
    fn cancellation_between_reads_discards_partial_work() {
        let folder = Fixture::new();
        let file = observe(&folder, &vec![0; 2 * CHUNK_SIZE]);
        let mut reads = 0;
        let error = Reader::new()
            .read(&file, Mode::Full, |_| {
                reads += 1;
                if reads == 2 {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(reads, 2);
    }

    #[test]
    fn a_truncated_read_invalidates_the_observation() {
        let folder = Fixture::new();
        let file = observe(&folder, &[0; 256]);
        let error = Reader::new()
            .read(&file, Mode::Full, |_| {
                fs::OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(&file.path)?;
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_path_replaced_during_read_invalidates_the_result() {
        let folder = Fixture::new();
        let file = observe(&folder, &[0; 256]);
        let replacement = folder.0.join("replacement.jpg");
        fs::write(&replacement, [0; 256]).unwrap();
        let error = Reader::new()
            .read(&file, Mode::Full, |_| {
                if replacement.exists() {
                    fs::rename(&file.path, folder.0.join("old.jpg"))?;
                    fs::rename(&replacement, &file.path)?;
                }
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_missing_name_reports_unavailability() {
        let folder = Fixture::new();
        let file = observe(&folder, &[0; 256]);
        fs::remove_file(&file.path).unwrap();
        let error = Reader::new()
            .read(&file, Mode::Full, |_| {
                panic!("must verify the observation before reading")
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    fn observe(folder: &Fixture, bytes: &[u8]) -> Observation {
        let path = folder.0.join("photo.jpg");
        fs::write(&path, bytes).unwrap();
        Observation::read(&path).unwrap()
    }
}
