// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>
//! Starting a persistent server on a data directory it cannot read.
#![cfg(feature = "persistent")]

use std::path::Path;
use verisim_api::{ApiConfig, AppState};

/// Every store the server keeps in a redb file.
const STORES: [&str; 7] = [
    "graph",
    "vector",
    "tensor",
    "semantic",
    "temporal",
    "provenance",
    "spatial",
];

#[tokio::test]
async fn a_store_in_an_unreadable_format_stops_the_start_and_is_not_touched() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../verisim-storage/tests/fixtures/redb-2.6.3-unclean.redb");
    let before = std::fs::read(fixture).unwrap();

    for store in STORES {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{store}.redb"));
        std::fs::write(&path, &before).unwrap();

        let config = ApiConfig {
            persistence_dir: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        };
        let error = match AppState::new_async(config).await {
            Ok(_) => panic!("{store}: the server started"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains(&format!("{store}.redb")), "{error}");
        assert!(error.contains("file format 2"), "{error}");
        assert!(std::fs::read(&path).unwrap() == before, "{store} changed");
    }
}
