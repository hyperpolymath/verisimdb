// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>
//! Store files written by earlier redb releases, opened by the current one.
//!
//! Each file in `fixtures/` was written by the release in its name: table
//! `main`, byte-slice keys and values as in `RedbBackend`, one commit for each
//! of `doc:1` = `first`, `doc:2` = `second` and `doc:3` = `third`. The
//! `unclean` ones come from a process that aborted without closing the file.
//! VeriSimDB has used redb 3.1 and 4.x; 2.6 is the last release that wrote the
//! older file format by default.
#![cfg(feature = "redb-backend")]

use std::path::{Path, PathBuf};
use verisim_storage::backend::StorageBackend;
use verisim_storage::redb_backend::RedbBackend;

fn copy_of(name: &str, dir: &Path) -> PathBuf {
    let from = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    let to = dir.join(name);
    std::fs::copy(from, &to).unwrap();
    to
}

#[tokio::test]
async fn files_from_earlier_versions_open_with_their_data_and_stay_writable() {
    for name in ["redb-3.1.1.redb", "redb-4.4.0-unclean.redb"] {
        let dir = tempfile::tempdir().unwrap();
        let path = copy_of(name, dir.path());
        let pair = |k: &str, v: &str| (k.as_bytes().to_vec(), v.as_bytes().to_vec());
        let mut expected = vec![
            pair("doc:1", "first"),
            pair("doc:2", "second"),
            pair("doc:3", "third"),
        ];
        {
            let store = RedbBackend::open(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
            let found = store.scan_prefix(b"doc:", 10).await.unwrap();
            assert_eq!(found, expected, "{name}");
            assert_eq!(
                store.get(b"doc:2").await.unwrap(),
                Some(b"second".to_vec()),
                "{name}"
            );
            store.put(b"doc:4", b"fourth").await.unwrap();
        }
        expected.push(pair("doc:4", "fourth"));
        let store = RedbBackend::open(&path).unwrap();
        assert_eq!(store.scan_prefix(b"doc:", 10).await.unwrap(), expected);
    }
}

#[test]
fn a_file_in_an_unreadable_format_is_refused_and_not_touched() {
    let dir = tempfile::tempdir().unwrap();
    let path = copy_of("redb-2.6.3-unclean.redb", dir.path());
    let before = std::fs::read(&path).unwrap();

    let error = RedbBackend::open(&path).unwrap_err().to_string();
    assert!(error.contains("redb-2.6.3-unclean.redb"), "{error}");
    assert!(error.contains("file format 2"), "{error}");
    assert!(error.contains("has not been changed"), "{error}");

    assert!(std::fs::read(&path).unwrap() == before, "the file changed");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn a_file_that_is_not_a_store_is_refused_and_not_touched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.redb");
    let text = "not a database\n".repeat(1000);
    std::fs::write(&path, &text).unwrap();
    assert!(RedbBackend::open(&path).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}
