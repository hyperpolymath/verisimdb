// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>
//! An acknowledged append must be readable after any crash, whatever the crash
//! left at the end of the log.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use verisim_time::Timestamp;
use verisim_wal::entry::MAX_ENTRY_SIZE;
use verisim_wal::segment::list_segments;
use verisim_wal::{SyncMode, WalEntry, WalModality, WalOperation, WalReader, WalWriter};

fn entry(id: &str) -> WalEntry {
    WalEntry {
        sequence: 0,
        timestamp: Timestamp::now(),
        operation: WalOperation::Insert,
        modality: WalModality::Document,
        entity_id: id.to_string(),
        payload: b"{\"body\":\"text\"}".to_vec(),
    }
}

fn append(dir: &Path, ids: &[&str]) {
    let mut writer = WalWriter::open(dir, SyncMode::Fsync).unwrap();
    for id in ids {
        writer.append(entry(id)).unwrap();
    }
}

fn ids(dir: &Path) -> Vec<String> {
    WalReader::open(dir)
        .unwrap()
        .replay_all()
        .unwrap()
        .map(|e| e.entity_id)
        .collect()
}

fn add_bytes(dir: &Path, bytes: &[u8]) {
    let last = list_segments(dir).unwrap().pop().unwrap();
    let mut file = OpenOptions::new().append(true).open(last.path).unwrap();
    file.write_all(bytes).unwrap();
}

#[test]
fn writes_acknowledged_after_a_crash_survive_every_possible_torn_tail() {
    let torn = entry("torn").serialize();
    for cut in 1..torn.len() {
        let dir = tempfile::tempdir().unwrap();
        append(dir.path(), &["before"]);
        add_bytes(dir.path(), &torn[..cut]);

        append(dir.path(), &["after-1", "after-2"]);

        assert_eq!(
            ids(dir.path()),
            ["before", "after-1", "after-2"],
            "crash after {cut} of {} bytes",
            torn.len()
        );
    }
}

#[test]
fn writes_after_a_zero_filled_tail_survive() {
    let dir = tempfile::tempdir().unwrap();
    append(dir.path(), &["before"]);
    // File systems can persist the new file length but not the new contents.
    add_bytes(dir.path(), &[0u8; 512]);
    append(dir.path(), &["after"]);
    assert_eq!(ids(dir.path()), ["before", "after"]);
}

#[test]
fn the_bytes_cut_off_are_kept_beside_the_segment() {
    let dir = tempfile::tempdir().unwrap();
    append(dir.path(), &["before"]);
    add_bytes(dir.path(), b"half an entry");
    append(dir.path(), &[]);

    let kept: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().contains(".torn-"))
        .collect();
    assert_eq!(kept.len(), 1);
    assert_eq!(fs::read(&kept[0]).unwrap(), b"half an entry");
}

#[test]
fn an_entry_no_reader_would_accept_is_refused_and_costs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut writer = WalWriter::open(dir.path(), SyncMode::Fsync).unwrap();
    writer.append(entry("before")).unwrap();
    let mut huge = entry("huge");
    huge.payload = vec![b'x'; MAX_ENTRY_SIZE as usize];
    assert!(writer.append(huge).is_err());
    assert_eq!(writer.append(entry("after")).unwrap(), 2);
    assert_eq!(ids(dir.path()), ["before", "after"]);
}

#[test]
fn rotating_by_hand_just_after_an_automatic_rotation_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let size = entry("e-0").serialize().len() as u64;
    let mut writer = WalWriter::open_with_max_size(dir.path(), SyncMode::Fsync, size * 2).unwrap();
    for id in ["e-0", "e-1", "e-2"] {
        writer.append(entry(id)).unwrap();
    }
    writer.rotate().unwrap();
    writer.append(entry("e-3")).unwrap();
    assert_eq!(ids(dir.path()), ["e-0", "e-1", "e-2", "e-3"]);
}

#[test]
fn a_segment_is_named_after_its_first_entry() {
    let dir = tempfile::tempdir().unwrap();
    let size = entry("e-0").serialize().len() as u64;
    let mut writer = WalWriter::open_with_max_size(dir.path(), SyncMode::Fsync, size * 2).unwrap();
    for id in ["e-0", "e-1", "e-2"] {
        writer.append(entry(id)).unwrap();
    }
    let starts: Vec<u64> = list_segments(dir.path())
        .unwrap()
        .iter()
        .map(|s| s.start_sequence)
        .collect();
    assert_eq!(starts, [0, 3]);
}
