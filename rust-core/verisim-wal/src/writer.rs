// SPDX-License-Identifier: MPL-2.0
//
// VeriSimDB Write-Ahead Log - Append-only writer
// Copyright (c) 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>
//
// The `WalWriter` is responsible for appending entries to the current WAL
// segment file, managing segment rotation, and controlling fsync behavior
// according to the configured `SyncMode`.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use verisim_time::Timestamp;

use crate::entry::{WalEntry, WalModality, WalOperation, MAX_ENTRY_SIZE};
use crate::error::{WalError, WalResult};
use crate::segment::{
    list_segments, scan_segment, segment_name, segment_path, sync_dir, SegmentInfo,
    DEFAULT_MAX_SEGMENT_SIZE,
};

// ---------------------------------------------------------------------------
// SyncMode
// ---------------------------------------------------------------------------

/// Controls how aggressively the WAL writer calls `fsync` to flush data to
/// stable storage.
#[derive(Debug, Clone)]
pub enum SyncMode {
    /// Call `fsync` after every single `append()`. This is the safest mode
    /// and guarantees that acknowledged writes survive a crash, but it is
    /// also the slowest.
    Fsync,

    /// Call `fsync` at most once per the specified duration. Writes between
    /// syncs may be lost on crash. This is a good balance between safety
    /// and throughput.
    Periodic(Duration),

    /// Never explicitly call `fsync`; rely on the OS page cache to flush
    /// data to disk eventually. This is the fastest mode but data loss is
    /// possible on crash.
    Async,
}

// ---------------------------------------------------------------------------
// WalWriter
// ---------------------------------------------------------------------------

/// An append-only writer for WAL segment files.
///
/// The writer maintains a monotonically increasing sequence counter and
/// automatically rotates to a new segment file when the current one exceeds
/// `max_segment_size`.
pub struct WalWriter {
    /// The directory containing all WAL segment files.
    wal_dir: PathBuf,

    /// The currently open segment file handle.
    current_file: File,

    /// Metadata about the current segment.
    current_segment: SegmentInfo,

    /// Monotonically increasing sequence number counter.
    next_sequence: u64,

    /// Maximum size (in bytes) of a single segment before rotation.
    max_segment_size: u64,

    /// How fsync is managed.
    sync_mode: SyncMode,

    /// Timestamp of the last fsync call (for `SyncMode::Periodic`).
    last_sync: Instant,

    /// Set once a failed write or fsync left the file in an unknown state.
    poisoned: Option<String>,
}

impl WalWriter {
    /// Open an existing WAL directory or initialize a new one.
    ///
    /// If the directory already contains segment files, the writer resumes
    /// from the end of the last segment (highest sequence number). An append
    /// that a crash interrupted is cut off first (its bytes are kept beside the
    /// segment, in a `.torn-` file): anything written after it would otherwise
    /// be unreadable. If the
    /// directory is empty or does not exist, a fresh segment is created
    /// starting at sequence 1.
    ///
    /// # Arguments
    ///
    /// * `wal_dir` - Path to the WAL directory. Created if it does not exist.
    /// * `sync_mode` - Controls fsync behavior.
    pub fn open(wal_dir: impl AsRef<Path>, sync_mode: SyncMode) -> WalResult<Self> {
        Self::open_with_max_size(wal_dir, sync_mode, DEFAULT_MAX_SEGMENT_SIZE)
    }

    /// Open the WAL directory with a custom maximum segment size.
    ///
    /// This is primarily useful for testing with small segment sizes.
    pub fn open_with_max_size(
        wal_dir: impl AsRef<Path>,
        sync_mode: SyncMode,
        max_segment_size: u64,
    ) -> WalResult<Self> {
        let wal_dir = wal_dir.as_ref().to_path_buf();

        // Ensure the WAL directory exists.
        if !wal_dir.exists() {
            fs::create_dir_all(&wal_dir)?;
            if let Some(parent) = wal_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
                sync_dir(parent)?;
            }
            info!(dir = %wal_dir.display(), "Created WAL directory");
        }

        // Discover existing segments.
        let segments = list_segments(&wal_dir)?;

        let (current_segment, current_file, next_sequence) = match segments.last() {
            None => {
                // Fresh WAL: create the first segment.
                let start_seq = 0;
                let path = segment_path(&wal_dir, start_seq);
                let file = create_segment(&wal_dir, &path)?;
                let segment = SegmentInfo {
                    path,
                    start_sequence: start_seq,
                    file_size: 0,
                };
                info!("Initialized fresh WAL at sequence 0");
                (segment, file, 1u64)
            }
            Some(last) => {
                // Resume from the last segment.
                let mut last = last.clone();
                let next_seq = Self::recover_tail(&mut last)?;
                let file = OpenOptions::new().append(true).open(&last.path)?;
                info!(
                    segment = %last.path.display(),
                    next_sequence = next_seq,
                    "Resuming WAL"
                );
                (last, file, next_seq)
            }
        };

        Ok(Self {
            wal_dir,
            current_file,
            current_segment,
            next_sequence,
            max_segment_size,
            sync_mode,
            last_sync: Instant::now(),
            poisoned: None,
        })
    }

    /// Append a new entry to the WAL.
    ///
    /// The entry's `sequence` field is overwritten with the next sequence
    /// number assigned by the writer. Returns the assigned sequence number.
    ///
    /// # Errors
    ///
    /// An entry larger than `MAX_ENTRY_SIZE` is refused, because no reader
    /// would accept it. If a write or fsync fails, the entry is not
    /// acknowledged and the writer either undoes it or stops accepting entries.
    pub fn append(&mut self, mut entry: WalEntry) -> WalResult<u64> {
        self.check_usable()?;

        let sequence = self.next_sequence;
        entry.sequence = sequence;

        let length = entry.encoded_length();
        if length > u64::from(MAX_ENTRY_SIZE) {
            return Err(WalError::EntryTooLarge {
                sequence,
                length: u32::try_from(length).unwrap_or(u32::MAX),
                max_length: MAX_ENTRY_SIZE,
            });
        }
        let bytes = entry.serialize();

        // Check if we need to rotate before writing.
        if self.current_segment.file_size + bytes.len() as u64 > self.max_segment_size {
            self.rotate()?;
        }

        if let Err(error) = self.current_file.write_all(&bytes) {
            // Part of the entry may be on disk. Left there, it would hide every
            // later entry from recovery.
            if let Err(undo) = self.current_file.set_len(self.current_segment.file_size) {
                self.poisoned = Some(format!("write failed ({error}), undo failed ({undo})"));
            }
            return Err(error.into());
        }
        self.current_segment.file_size += bytes.len() as u64;
        self.next_sequence += 1;

        // Handle sync according to the configured mode.
        self.maybe_sync()?;

        debug!(sequence, entity_id = %entry.entity_id, "Appended WAL entry");

        Ok(sequence)
    }

    /// Force an immediate `fsync` of the current segment file, regardless
    /// of the configured `SyncMode`.
    pub fn sync(&mut self) -> WalResult<()> {
        self.check_usable()?;
        // After a failed fsync the kernel may have dropped the dirty pages, so a
        // later fsync that succeeds proves nothing about these entries.
        if let Err(error) = self.current_file.sync_all() {
            self.poisoned = Some(format!("fsync failed ({error})"));
            return Err(error.into());
        }
        self.last_sync = Instant::now();
        Ok(())
    }

    /// Write a checkpoint entry to the WAL.
    ///
    /// A checkpoint marks a point in the log where all preceding entries
    /// have been durably applied to the modality stores. During recovery,
    /// replay can start from the last checkpoint instead of the beginning.
    ///
    /// Returns the sequence number of the checkpoint entry.
    pub fn checkpoint(&mut self) -> WalResult<u64> {
        let entry = WalEntry {
            sequence: 0, // Will be overwritten by append().
            timestamp: Timestamp::now(),
            operation: WalOperation::Checkpoint,
            modality: WalModality::All,
            entity_id: String::new(),
            payload: Vec::new(),
        };

        let sequence = self.append(entry)?;

        // Always fsync after a checkpoint for crash safety.
        self.sync()?;

        info!(sequence, "WAL checkpoint written");

        Ok(sequence)
    }

    /// Rotate to a new segment file.
    ///
    /// The current segment is fsynced and closed, and a new segment file is
    /// created starting at the current `next_sequence` value. Does nothing if
    /// the current segment already bears that name.
    pub fn rotate(&mut self) -> WalResult<()> {
        // Sync the current segment before closing.
        self.sync()?;

        let new_start = self.next_sequence;
        let new_path = segment_path(&self.wal_dir, new_start);
        if new_path == self.current_segment.path {
            return Ok(());
        }
        let new_file = create_segment(&self.wal_dir, &new_path)?;

        info!(
            old_segment = %self.current_segment.path.display(),
            new_segment = %new_path.display(),
            start_sequence = new_start,
            "Rotated WAL segment"
        );

        self.current_file = new_file;
        self.current_segment = SegmentInfo {
            path: new_path,
            start_sequence: new_start,
            file_size: 0,
        };

        Ok(())
    }

    /// Returns the sequence number that will be assigned to the next entry.
    pub fn next_sequence(&self) -> u64 {
        self.next_sequence
    }

    /// Returns the path to the WAL directory.
    pub fn wal_dir(&self) -> &Path {
        &self.wal_dir
    }

    /// Returns a reference to the current segment's metadata.
    pub fn current_segment(&self) -> &SegmentInfo {
        &self.current_segment
    }

    // -----------------------------------------------------------------------
    // Private helpers
    // -----------------------------------------------------------------------

    /// Conditionally call fsync based on the configured sync mode.
    fn maybe_sync(&mut self) -> WalResult<()> {
        match &self.sync_mode {
            SyncMode::Fsync => {
                self.sync()?;
            }
            SyncMode::Periodic(interval) => {
                if self.last_sync.elapsed() >= *interval {
                    self.sync()?;
                }
            }
            SyncMode::Async => {
                // No-op: rely on OS page cache.
            }
        }
        Ok(())
    }

    /// Refuse to go on after a failure whose effect on the file is unknown.
    fn check_usable(&self) -> WalResult<()> {
        match &self.poisoned {
            Some(reason) => Err(WalError::Poisoned(reason.clone())),
            None => Ok(()),
        }
    }

    /// Cut an interrupted append off the last segment and return the next
    /// sequence number.
    ///
    /// Entries appended after unreadable bytes cannot be found by recovery, so
    /// the segment must end on an entry boundary before it is written again.
    /// Damage that is followed by readable entries is left as it is: it is not
    /// a torn tail, and [`WalReader::replay_verified`](crate::WalReader) reports it.
    fn recover_tail(segment: &mut SegmentInfo) -> WalResult<u64> {
        let data = fs::read(&segment.path)?;
        let scan = scan_segment(&data);

        if let Some(reason) = scan.tail {
            let kept = scan.valid_len;
            let mut aside = segment.path.clone().into_os_string();
            aside.push(format!(".torn-{kept}"));
            let aside = PathBuf::from(aside);
            let mut copy = OpenOptions::new().create(true).append(true).open(&aside)?;
            copy.write_all(&data[kept..])?;
            copy.sync_all()?;
            if let Some(dir) = segment.path.parent() {
                sync_dir(dir)?;
            }

            let file = OpenOptions::new().write(true).open(&segment.path)?;
            file.set_len(kept as u64)?;
            file.sync_all()?;
            segment.file_size = kept as u64;
            warn!(
                segment = %segment_name(&segment.path),
                offset = kept,
                bytes = data.len() - kept,
                saved_as = %aside.display(),
                reason,
                "Cut an interrupted append off the WAL"
            );
        }

        let after_last = scan.entries.iter().map(|e| e.sequence + 1).max();
        Ok(after_last.unwrap_or(0).max(segment.start_sequence).max(1))
    }
}

/// Create a segment file that must not exist yet, and make its name durable.
fn create_segment(wal_dir: &Path, path: &Path) -> WalResult<File> {
    let file = OpenOptions::new()
        .append(true)
        .create_new(true)
        .open(path)?;
    sync_dir(wal_dir)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::{WalModality, WalOperation};
    use tempfile::TempDir;

    /// Helper: create a test WAL entry.
    fn test_entry(modality: WalModality) -> WalEntry {
        WalEntry {
            sequence: 0,
            timestamp: Timestamp::now(),
            operation: WalOperation::Insert,
            modality,
            entity_id: "test-entity".to_string(),
            payload: b"{}".to_vec(),
        }
    }

    #[test]
    fn test_open_fresh_directory() {
        let dir = TempDir::new().unwrap();
        let writer = WalWriter::open(dir.path(), SyncMode::Async).unwrap();
        assert_eq!(writer.next_sequence(), 1);
    }

    #[test]
    fn test_append_increments_sequence() {
        let dir = TempDir::new().unwrap();
        let mut writer = WalWriter::open(dir.path(), SyncMode::Async).unwrap();

        let seq1 = writer.append(test_entry(WalModality::Graph)).unwrap();
        let seq2 = writer.append(test_entry(WalModality::Vector)).unwrap();
        let seq3 = writer.append(test_entry(WalModality::Tensor)).unwrap();

        assert_eq!(seq1, 1);
        assert_eq!(seq2, 2);
        assert_eq!(seq3, 3);
        assert_eq!(writer.next_sequence(), 4);
    }

    #[test]
    fn test_checkpoint_writes_entry() {
        let dir = TempDir::new().unwrap();
        let mut writer = WalWriter::open(dir.path(), SyncMode::Async).unwrap();

        writer.append(test_entry(WalModality::Graph)).unwrap();
        writer.append(test_entry(WalModality::Vector)).unwrap();
        let cp_seq = writer.checkpoint().unwrap();

        assert_eq!(cp_seq, 3);
        assert_eq!(writer.next_sequence(), 4);
    }

    #[test]
    fn test_segment_rotation() {
        let dir = TempDir::new().unwrap();
        // Use a tiny max segment size to force rotation.
        let mut writer = WalWriter::open_with_max_size(dir.path(), SyncMode::Async, 100).unwrap();

        // Write entries until rotation occurs.
        for _ in 0..10 {
            writer.append(test_entry(WalModality::Document)).unwrap();
        }

        let segments = list_segments(dir.path()).unwrap();
        assert!(
            segments.len() > 1,
            "Expected multiple segments after rotation, got {}",
            segments.len()
        );
    }

    #[test]
    fn test_resume_after_close() {
        let dir = TempDir::new().unwrap();

        // Write some entries.
        {
            let mut writer = WalWriter::open(dir.path(), SyncMode::Fsync).unwrap();
            writer.append(test_entry(WalModality::Graph)).unwrap();
            writer.append(test_entry(WalModality::Vector)).unwrap();
            writer.append(test_entry(WalModality::Tensor)).unwrap();
        }

        // Re-open and verify sequence continues.
        {
            let mut writer = WalWriter::open(dir.path(), SyncMode::Fsync).unwrap();
            let seq = writer.append(test_entry(WalModality::Semantic)).unwrap();
            assert_eq!(seq, 4, "Expected sequence 4 after resuming, got {seq}");
        }
    }

    #[test]
    fn test_open_creates_directory() {
        let dir = TempDir::new().unwrap();
        let wal_path = dir.path().join("subdir").join("wal");
        assert!(!wal_path.exists());

        let _writer = WalWriter::open(&wal_path, SyncMode::Async).unwrap();
        assert!(wal_path.exists());
    }

    #[test]
    fn test_fsync_mode() {
        let dir = TempDir::new().unwrap();
        let mut writer = WalWriter::open(dir.path(), SyncMode::Fsync).unwrap();

        // Should not panic or error even with fsync on every write.
        for _ in 0..5 {
            writer.append(test_entry(WalModality::Temporal)).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn no_entry_is_accepted_after_a_failed_fsync() {
        let dir = TempDir::new().unwrap();
        let mut writer = WalWriter::open(dir.path(), SyncMode::Fsync).unwrap();
        let good = std::mem::replace(
            &mut writer.current_file,
            // Accepts writes but not fsync.
            OpenOptions::new().write(true).open("/dev/null").unwrap(),
        );
        assert!(writer.append(test_entry(WalModality::Graph)).is_err());

        writer.current_file = good;
        assert!(matches!(
            writer.append(test_entry(WalModality::Graph)),
            Err(WalError::Poisoned(_))
        ));
    }

    #[test]
    fn a_failed_write_that_cannot_be_undone_stops_the_writer() {
        let dir = TempDir::new().unwrap();
        let mut writer = WalWriter::open(dir.path(), SyncMode::Fsync).unwrap();
        let path = writer.current_segment.path.clone();
        let good = std::mem::replace(&mut writer.current_file, File::open(path).unwrap());
        assert!(writer.append(test_entry(WalModality::Graph)).is_err());

        writer.current_file = good;
        assert!(matches!(
            writer.append(test_entry(WalModality::Graph)),
            Err(WalError::Poisoned(_))
        ));
    }

    #[test]
    fn test_periodic_sync_mode() {
        let dir = TempDir::new().unwrap();
        let mut writer =
            WalWriter::open(dir.path(), SyncMode::Periodic(Duration::from_millis(10))).unwrap();

        for _ in 0..5 {
            writer.append(test_entry(WalModality::Temporal)).unwrap();
        }

        // Explicit sync should always work.
        writer.sync().unwrap();
    }
}
