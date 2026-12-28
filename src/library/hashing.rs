//! Give background reads one disk budget across all drives.

use std::collections::{HashSet, VecDeque};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use super::{HashProgress, Worker};
use crate::catalog::{Catalog, HashSpeed, HashUpdate, IndexedFile, Result};
use crate::fingerprint::{Fingerprint, Mode, Reader};
use crate::scan::{self, Source, Status};

// PERF: Limit both streaming reads and seeks through small files.
const SHOW_PROGRESS_BYTES: u64 = 16 * 1024 * 1024;
const OPEN_INTERVAL: Duration = Duration::from_millis(50);

pub(super) struct Hashing {
    pub playback_busy: Arc<AtomicBool>,
    limit_mib: Arc<AtomicU32>,
    bytes_read: Arc<AtomicU64>,
    finished_reads: u64,
    samples: VecDeque<Reading>,
    jobs: SyncSender<Job>,
    results: Receiver<(Job, Outcome)>,
    reading: bool,
    cancelled: Arc<AtomicBool>,
    sources: Arc<[Source]>,
    unavailable: HashSet<i64>,
    work: VecDeque<Step>,
    focus: Option<i64>,
    after: i64,
    remaining: bool,
}

struct Reading {
    at: Instant,
    read: u64,
    checked: u64,
}

enum Step {
    Sample(i64),
    Match(i64),
    Finish(i64),
}

struct Job {
    item: IndexedFile,
    mode: Mode,
    sources: Arc<[Source]>,
    cancelled: Arc<AtomicBool>,
    playback_busy: Arc<AtomicBool>,
    limit_mib: Arc<AtomicU32>,
    bytes_read: Arc<AtomicU64>,
}

enum Outcome {
    Read(Fingerprint),
    Unavailable(Option<i64>),
    Failed(io::ErrorKind),
}

impl Worker {
    pub(super) fn restart_hashing(&mut self) -> Result<()> {
        let paused = self.catalog.hashing_paused()?;
        let totals = self.catalog.hash_totals()?;
        let (completed, total) = totals.files;
        self.state.hashing = HashProgress {
            speed: self.state.hashing.speed,
            paused,
            completed,
            total,
            completed_bytes: totals.completed_bytes,
            total_bytes: totals.total_bytes,
            active: !paused && completed < total,
            ..HashProgress::default()
        };
        self.catalog.restart_hashing()?;
        self.hashing.restart(self.catalog.sources()?);
        Ok(())
    }

    pub(super) fn set_hash_speed(&mut self, speed: HashSpeed) -> Result<()> {
        self.catalog.set_hash_speed(speed)?;
        self.state.hashing.speed = speed;
        self.state.hashing.clear_rate();
        self.hashing.samples.clear();
        self.hashing
            .limit_mib
            .store(speed.limit_mib().unwrap_or_default(), Ordering::Relaxed);
        Ok(())
    }

    pub(super) fn pause_hashing(&mut self, paused: bool) -> Result<()> {
        self.catalog.pause_hashing(paused)?;
        self.state.hashing.paused = paused;
        if paused {
            self.hashing.cancel();
            self.state.hashing.active = false;
            self.state.hashing.file_bytes = None;
            self.state.hashing.clear_rate();
        } else if !self.state.scanning {
            self.restart_hashing()?;
        }
        Ok(())
    }

    /// Keep a stalled drive off the command thread. Yield between
    /// pages even when every pending file is currently inaccessible.
    pub(super) fn hash_step(&mut self) -> Result<bool> {
        let changed = self.advance_hashing()?;
        let progress = &mut self.state.hashing;
        let updated = self.hashing.measure(progress, Instant::now());
        Ok(changed || (updated && self.state.page == super::Page::Folders))
    }

    fn advance_hashing(&mut self) -> Result<bool> {
        if self.hashing.reading {
            let (job, outcome) = match self.hashing.results.recv_timeout(Duration::from_millis(10))
            {
                Ok(pair) => pair,
                Err(RecvTimeoutError::Timeout) => {
                    let Some((bytes, _)) = &mut self.state.hashing.file_bytes else {
                        return Ok(false);
                    };
                    let latest = self.hashing.bytes_read.load(Ordering::Relaxed);
                    let changed = latest != *bytes;
                    *bytes = latest;
                    return Ok(changed && self.state.page == super::Page::Folders);
                }
                Err(RecvTimeoutError::Disconnected) => return Err("File reader stopped.".into()),
            };
            self.hashing.reading = false;
            self.hashing.finished_reads += self.hashing.bytes_read.swap(0, Ordering::Relaxed);
            self.state.hashing.file_bytes = None;
            if job.cancelled.load(Ordering::Relaxed) {
                self.hashing.samples.clear();
                return Ok(false);
            }
            self.accept_hash(&job.item, outcome)?;
            return Ok(true);
        }
        let current = self.state.current.as_ref().map(|item| item.token.id);
        if !self
            .hashing
            .schedule(&self.catalog, current, &mut self.state.hashing)?
        {
            self.state.hashing.active = false;
        }
        Ok(!self.hashing.reading)
    }

    fn accept_hash(&mut self, item: &IndexedFile, outcome: Outcome) -> Result<()> {
        let progress = &mut self.state.hashing;
        match outcome {
            Outcome::Read(result) => {
                let update = self.catalog.record_fingerprint(item, &result)?;
                if update == HashUpdate::Moved {
                    self.state.library_progress = None;
                    self.queue_changed = true;
                    if self.state.page == super::Page::Rejected {
                        self.catalog.populate_rejections(false)?;
                    }
                } else if update == HashUpdate::TrashReady {
                    self.queue_changed = true;
                }
                if update != HashUpdate::Stale && result.digest.is_some() {
                    progress.completed += 1;
                    progress.completed_bytes += item.file.stamp.size;
                    // A peer can be unchecked or have a different
                    // decision by the time the read completes.
                    if self.state.filters.duplicates_only && !self.queue_changed {
                        self.queue_changed = self.catalog.has_duplicate(item.token.id)?;
                    }
                }
                return Ok(());
            }
            Outcome::Unavailable(root) => {
                if let Some(id) = root {
                    self.hashing.unavailable.insert(id);
                }
                progress.waiting += 1;
            }
            Outcome::Failed(kind) => {
                if kind == io::ErrorKind::InvalidData {
                    self.catalog.invalidate_fingerprint(item.token)?;
                }
                progress.errors += 1;
            }
        }
        self.catalog.block_hash(item.token.id)
    }
}

impl Hashing {
    pub fn new(speed: HashSpeed) -> Self {
        let (jobs, requests) = mpsc::sync_channel(1);
        let (send, results) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut next = Instant::now();
            let mut reader = Reader::new();
            while let Ok(job) = requests.recv() {
                let outcome = read_job(&mut reader, &job, &mut next);
                if send.send((job, outcome)).is_err() {
                    break;
                }
            }
        });
        Self {
            jobs,
            results,
            reading: false,
            playback_busy: Arc::default(),
            limit_mib: Arc::new(AtomicU32::new(speed.limit_mib().unwrap_or_default())),
            bytes_read: Arc::default(),
            finished_reads: 0,
            samples: VecDeque::new(),
            cancelled: Arc::default(),
            sources: Arc::default(),
            unavailable: HashSet::new(),
            work: VecDeque::new(),
            focus: None,
            after: 0,
            remaining: false,
        }
    }

    pub fn between_pages(&self) -> bool {
        !self.reading && self.work.is_empty()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    fn restart(&mut self, sources: Vec<Source>) {
        self.cancel();
        self.samples.clear();
        self.cancelled = Arc::default();
        self.sources = sources.into();
        self.unavailable.clear();
        self.work.clear();
        self.focus = None;
        self.after = 0;
        self.remaining = false;
    }

    fn measure(&mut self, progress: &mut HashProgress, now: Instant) -> bool {
        if !progress.active || progress.completed == progress.total {
            progress.clear_rate();
            return false;
        }
        if progress.waiting > 0 || progress.errors > 0 {
            progress.eta = None;
        }
        // PERF: Two samples per second keep the display responsive
        // without redrawing for every read. Smooth over five seconds.
        if self
            .samples
            .back()
            .is_some_and(|last| now - last.at < Duration::from_millis(500))
        {
            return false;
        }
        self.samples
            .retain(|sample| now - sample.at <= Duration::from_secs(5));
        let read = self.finished_reads + self.bytes_read.load(Ordering::Relaxed);
        let checked = progress.checked_bytes();
        self.samples.push_back(Reading {
            at: now,
            read,
            checked,
        });
        let first = &self.samples[0];
        let elapsed = now - first.at;
        progress.clear_rate();
        if elapsed < Duration::from_secs(1) || read == first.read {
            return true;
        }
        let rate = |bytes| u64::try_from(u128::from(bytes) * 1000 / elapsed.as_millis()).ok();
        progress.bytes_per_second = rate(read - first.read);
        // Samples use bandwidth but do not finish a file. Only net
        // progress can predict how much longer the whole pass needs.
        if progress.waiting == 0
            && progress.errors == 0
            && checked < progress.total_bytes
            && let Some(speed) = rate(checked.saturating_sub(first.checked))
            && speed > 0
        {
            let remaining = progress.total_bytes - checked;
            progress.eta = Some(Duration::from_secs(remaining.div_ceil(speed)));
        }
        true
    }

    fn schedule(
        &mut self,
        catalog: &Catalog,
        current: Option<i64>,
        progress: &mut HashProgress,
    ) -> Result<bool> {
        if self.work.is_empty() && !self.fill_page(catalog, current)? {
            return Ok(false);
        }
        while let Some(step) = self.work.pop_front() {
            let (id, mode) = match step {
                Step::Sample(id) if catalog.needs_sample(id)? => (id, Mode::Sample),
                Step::Match(id) => {
                    let Some(peer) = catalog.sample_peer(id)? else {
                        continue;
                    };
                    // The matching sample may be on an earlier page.
                    // Give both files priority over singleton reads.
                    self.work.push_front(Step::Finish(peer));
                    (id, Mode::Full)
                }
                Step::Finish(id) => (id, Mode::Full),
                Step::Sample(_) => continue,
            };
            let Some(item) = catalog.pending_file(id)? else {
                continue;
            };
            let source = scan::known_source(&item.file, &self.sources);
            if source.is_none_or(|source| self.unavailable.contains(&source.id)) {
                catalog.block_hash(id)?;
                progress.waiting += 1;
                continue;
            }
            // Avoid flashing progress for samples and short reads.
            if mode == Mode::Full && item.file.stamp.size >= SHOW_PROGRESS_BYTES {
                progress.file_bytes = Some((0, item.file.stamp.size));
            }
            self.jobs.send(Job {
                limit_mib: Arc::clone(&self.limit_mib),
                bytes_read: Arc::clone(&self.bytes_read),
                item,
                mode,
                sources: Arc::clone(&self.sources),
                cancelled: Arc::clone(&self.cancelled),
                playback_busy: Arc::clone(&self.playback_busy),
            })?;
            self.reading = true;
            break;
        }
        Ok(true)
    }

    fn fill_page(&mut self, catalog: &Catalog, current: Option<i64>) -> Result<bool> {
        // PERF: Sample candidates before matching them. A second pass
        // streams unmatched files so future drives can use the index.
        let ids = if let Some(id) = current
            && self.focus != current
        {
            self.focus = current;
            catalog.nearby_pending(id)?
        } else {
            let mut ids = catalog.pending(self.after)?;
            if ids.is_empty() && !self.remaining {
                self.remaining = true;
                ids = catalog.pending(0)?;
            }
            let Some(last) = ids.last() else {
                return Ok(false);
            };
            self.after = *last;
            if self.remaining {
                self.work.extend(ids.into_iter().map(Step::Finish));
                return Ok(true);
            }
            ids
        };
        self.work.extend(ids.iter().copied().map(Step::Sample));
        self.work.extend(ids.into_iter().map(Step::Match));
        Ok(true)
    }
}

impl Drop for Hashing {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn read_job(reader: &mut Reader, job: &Job, next: &mut Instant) -> Outcome {
    if !wait_for_disk(job, *next) {
        return Outcome::Failed(io::ErrorKind::Interrupted);
    }
    *next = Instant::now() + OPEN_INTERVAL;
    let status = scan::known_status(&job.item.file, &job.sources);
    if !matches!(status, Status::Online | Status::Uncertain) {
        // A missing child directory or a nested mount is local to
        // this file. Suppress siblings only if the root also failed.
        let root = scan::known_source(&job.item.file, &job.sources)
            .filter(|root| !matches!(root.known_root_status(), Status::Online | Status::Uncertain))
            .map(|root| root.id);
        return Outcome::Unavailable(root);
    }
    let mut read_at = Instant::now();
    let mut requested = 0;
    let result = reader.read(&job.item.file, job.mode, |bytes| {
        // The next request confirms the previous chunk was read.
        // Partial bytes never count as a completed fingerprint.
        job.bytes_read.store(requested, Ordering::Relaxed);
        requested += bytes as u64;
        if !wait_for_disk(job, read_at) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        read_at = Instant::now() + read_duration(bytes, job.limit_mib.load(Ordering::Relaxed));
        *next = (*next).max(read_at);
        Ok(())
    });
    match result {
        Ok(hash) => {
            // A sample has no next chunk. Count its read here and
            // exclude the final EOF probe on a full read.
            job.bytes_read
                .store(requested.min(job.item.file.stamp.size), Ordering::Relaxed);
            Outcome::Read(hash)
        }
        Err(error) => Outcome::Failed(error.kind()),
    }
}

fn wait_for_disk(job: &Job, deadline: Instant) -> bool {
    loop {
        if job.cancelled.load(Ordering::Relaxed) {
            return false;
        }
        let wait = deadline.saturating_duration_since(Instant::now());
        if job.playback_busy.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(10));
        } else if wait.is_zero() {
            return true;
        } else {
            thread::sleep(wait.min(Duration::from_millis(10)));
        }
    }
}

fn read_duration(bytes: usize, limit_mib: u32) -> Duration {
    // Zero disables pacing. Cancellation and playback checks still
    // run before every chunk, even at Maximum.
    if limit_mib == 0 {
        return Duration::ZERO;
    }
    Duration::from_secs(u64::try_from(bytes).expect("Chunk lengths fit in u64"))
        / (limit_mib * 1024 * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_count_toward_speed_but_only_full_reads_predict_completion() {
        let mut reader = Hashing::new(HashSpeed::Maximum);
        let start = Instant::now();
        let mut progress = HashProgress {
            active: true,
            total: 3,
            total_bytes: 100_000_000,
            ..HashProgress::default()
        };
        reader.measure(&mut progress, start);
        reader.finished_reads = 1_000_000;
        reader.measure(&mut progress, start + Duration::from_secs(1));
        assert_eq!(progress.bytes_per_second, Some(1_000_000));
        assert_eq!(progress.eta, None);

        reader.bytes_read.store(20_000_000, Ordering::Relaxed);
        progress.file_bytes = Some((20_000_000, 50_000_000));
        reader.measure(&mut progress, start + Duration::from_secs(2));
        assert_eq!(progress.bytes_per_second, Some(10_500_000));
        assert_eq!(progress.eta, Some(Duration::from_secs(8)));

        progress.waiting = 1;
        reader.measure(&mut progress, start + Duration::from_secs(3));
        assert!(progress.bytes_per_second.is_some());
        assert_eq!(progress.eta, None);
        reader.measure(&mut progress, start + Duration::from_secs(8));
        assert_eq!(progress.bytes_per_second, None);
    }

    #[test]
    fn the_recent_rate_replaces_earlier_slow_reads() {
        let mut reader = Hashing::new(HashSpeed::Fast);
        let mut progress = HashProgress {
            active: true,
            total: 10,
            total_bytes: 1_000,
            ..HashProgress::default()
        };
        let start = Instant::now();
        reader.measure(&mut progress, start);
        for seconds in 1..=6 {
            reader.finished_reads = 10 + (seconds - 1) * 100;
            progress.completed_bytes = reader.finished_reads;
            reader.measure(&mut progress, start + Duration::from_secs(seconds));
        }
        assert_eq!(progress.bytes_per_second, Some(100));
        assert_eq!(progress.eta, Some(Duration::from_secs(5)));
        progress.active = false;
        reader.measure(&mut progress, start + Duration::from_secs(7));
        assert_eq!((progress.bytes_per_second, progress.eta), (None, None));
    }

    #[test]
    fn throughput_budget_is_per_byte_and_caps_small_file_opens() {
        let background = HashSpeed::Background.limit_mib().unwrap();
        let fast = HashSpeed::Fast.limit_mib().unwrap();
        let maximum = HashSpeed::Maximum.limit_mib().unwrap_or_default();
        assert_eq!(
            read_duration(1024 * 1024, background),
            Duration::from_micros(62_500)
        );
        assert_eq!(
            read_duration(16 * 1024 * 1024, background),
            Duration::from_secs(1)
        );
        assert_eq!(
            read_duration(80 * 1024 * 1024, fast),
            Duration::from_secs(1)
        );
        assert_eq!(read_duration(80 * 1024 * 1024, maximum), Duration::ZERO);
        assert_eq!(OPEN_INTERVAL * 20, Duration::from_secs(1));
    }
}
