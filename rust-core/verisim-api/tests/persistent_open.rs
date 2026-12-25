// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>
//! Starting a persistent server on a data directory it cannot read.
#![cfg(feature = "persistent")]

use std::path::Path;
use verisim_api::{ApiConfig, AppState};
use verisim_octad::{
    OctadGraphInput, OctadId, OctadInput, OctadProvenanceInput, OctadSemanticInput,
    OctadSpatialInput, OctadStore, OctadTensorInput, OctadVectorInput,
};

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

/// The key of the octad in the damaged directories.
const KEY: &str = "damage-probe";

fn config(dir: &Path) -> ApiConfig {
    ApiConfig {
        vector_dimension: 3,
        persistence_dir: Some(dir.to_string_lossy().into_owned()),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_store_in_an_unreadable_format_stops_the_start_and_is_not_touched() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../verisim-storage/tests/fixtures/redb-2.6.3-unclean.redb");
    let before = std::fs::read(fixture).unwrap();

    for store in STORES {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{store}.redb"));
        std::fs::write(&path, &before).unwrap();

        let error = match AppState::new_async(config(dir.path())).await {
            Ok(_) => panic!("{store}: the server started"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains(&format!("{store}.redb")), "{error}");
        assert!(error.contains("file format 2"), "{error}");
        assert!(std::fs::read(&path).unwrap() == before, "{store} changed");
    }
}

/// One octad with content for every store, then a clean stop.
async fn write_and_stop(dir: &Path) {
    let state = AppState::new_async(config(dir)).await.unwrap();
    let input = OctadInput {
        graph: Some(OctadGraphInput {
            relationships: vec![("knows".into(), "other".into())],
        }),
        vector: Some(OctadVectorInput {
            embedding: vec![1.0, 0.5, 0.25],
            model: None,
        }),
        tensor: Some(OctadTensorInput {
            shape: vec![2],
            data: vec![1.0, 2.0],
        }),
        semantic: Some(OctadSemanticInput {
            types: vec!["https://example.org/T".into()],
            properties: Default::default(),
        }),
        provenance: Some(OctadProvenanceInput {
            event_type: "created".into(),
            actor: "test".into(),
            source: None,
            description: "written by the test".into(),
        }),
        spatial: Some(OctadSpatialInput {
            latitude: 51.5,
            longitude: -0.1,
            altitude: None,
            geometry_type: None,
            srid: None,
            properties: Default::default(),
        }),
        ..Default::default()
    };
    state
        .octad_store
        .create_with_id(OctadId::new(KEY), input)
        .await
        .unwrap();
}

/// Flip one bit in the last copy of `text`, the one the newest commit uses.
fn damage(bytes: &[u8], text: &str) -> Vec<u8> {
    let at = bytes
        .windows(text.len())
        .rposition(|window| window == text.as_bytes())
        .unwrap_or_else(|| panic!("{text:?} is not in the file"));
    let mut damaged = bytes.to_vec();
    damaged[at] ^= 1;
    damaged
}

#[tokio::test]
async fn a_damaged_store_stops_the_start_and_is_not_touched() {
    let dir = tempfile::tempdir().unwrap();
    write_and_stop(dir.path()).await;
    AppState::new_async(config(dir.path()))
        .await
        .expect("the undamaged directory opens again");

    let mut started = Vec::new();
    for store in STORES {
        let path = dir.path().join(format!("{store}.redb"));
        let good = std::fs::read(&path).unwrap();
        // The name of the table, without which it seems not to exist, and the
        // key of the octad.
        let table = if store == "graph" { "triples" } else { "main" };
        for text in [table, KEY] {
            let damaged = damage(&good, text);
            std::fs::write(&path, &damaged).unwrap();
            match AppState::new_async(config(dir.path())).await {
                Ok(_) => started.push(format!("{store}, damaged at {text:?}")),
                Err(error) => {
                    let error = error.to_string();
                    assert!(error.contains(&format!("{store}.redb")), "{error}");
                    assert!(error.contains("is damaged"), "{error}");
                    assert!(std::fs::read(&path).unwrap() == damaged, "{store} changed");
                }
            }
            std::fs::write(&path, &good).unwrap();
        }
    }
    assert!(started.is_empty(), "the server started with: {started:#?}");
}

#[tokio::test]
async fn a_table_of_another_kind_stops_the_start() {
    for store in STORES {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{store}.redb"));
        let table = if store == "graph" { "triples" } else { "main" };
        let database = redb::Database::create(&path).unwrap();
        let transaction = database.begin_write().unwrap();
        transaction
            .open_table(redb::TableDefinition::<u64, u64>::new(table))
            .unwrap()
            .insert(1, 2)
            .unwrap();
        transaction.commit().unwrap();
        drop(database);

        let error = match AppState::new_async(config(dir.path())).await {
            Ok(_) => panic!("{store}: the server started"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains(&format!("{store}.redb")), "{error}");
        assert!(error.contains(&format!("open table: {table}")), "{error}");
    }
}
