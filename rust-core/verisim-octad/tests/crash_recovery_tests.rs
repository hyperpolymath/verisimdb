// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>
//
// Crash recovery integration tests for VeriSimDB Phase 1.4.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use verisim_document::TantivyDocumentStore;
use verisim_graph::SimpleGraphStore;
use verisim_octad::{
    InMemoryOctadStore, OctadConfig, OctadDocumentInput, OctadId, OctadInput, OctadSnapshot,
    OctadSpatialInput, OctadStore, OctadTensorInput, OctadVectorInput,
};
use verisim_semantic::InMemorySemanticStore;
use verisim_temporal::InMemoryVersionStore;
use verisim_tensor::InMemoryTensorStore;
use verisim_vector::{BruteForceVectorStore, DistanceMetric};

type TestStore = InMemoryOctadStore<
    SimpleGraphStore,
    BruteForceVectorStore,
    TantivyDocumentStore,
    InMemoryTensorStore,
    InMemorySemanticStore,
    InMemoryVersionStore<OctadSnapshot>,
    verisim_provenance::InMemoryProvenanceStore,
    verisim_spatial::InMemorySpatialStore,
>;

fn create_store(wal_dir: &str) -> TestStore {
    let config = OctadConfig::default();
    InMemoryOctadStore::new(
        config,
        Arc::new(SimpleGraphStore::new()),
        Arc::new(BruteForceVectorStore::new(3, DistanceMetric::Cosine)),
        Arc::new(TantivyDocumentStore::in_memory().unwrap()),
        Arc::new(InMemoryTensorStore::new()),
        Arc::new(InMemorySemanticStore::new()),
        Arc::new(InMemoryVersionStore::new()),
        Arc::new(verisim_provenance::InMemoryProvenanceStore::new()),
        Arc::new(verisim_spatial::InMemorySpatialStore::new()),
    )
    .with_wal(wal_dir, verisim_wal::SyncMode::Fsync)
    .expect("WAL init")
}

fn doc(title: &str, body: &str) -> OctadInput {
    OctadInput {
        document: Some(OctadDocumentInput {
            title: title.into(),
            body: body.into(),
            fields: HashMap::new(),
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn crash_recovery_single_entity() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("wal");
    std::fs::create_dir_all(&wal).unwrap();

    let entity_id;
    {
        let store = create_store(wal.to_str().unwrap());
        let octad = store.create(doc("Test", "Survives crash")).await.unwrap();
        entity_id = octad.id;
        // Crash — no graceful_shutdown
    }

    {
        let store = create_store(wal.to_str().unwrap());
        let n: usize = store.replay_wal(&wal).await.unwrap();
        assert!(n > 0, "Should recover entity");
        assert!(store.get(&entity_id).await.unwrap().is_some());
    }
}

#[tokio::test]
async fn graceful_shutdown_then_restart() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("wal");
    std::fs::create_dir_all(&wal).unwrap();

    let entity_id;
    {
        let store = create_store(wal.to_str().unwrap());
        let octad = store.create(doc("Graceful", "Clean")).await.unwrap();
        entity_id = octad.id;
        store.graceful_shutdown().await.unwrap();
    }

    {
        let store = create_store(wal.to_str().unwrap());
        let n: usize = store.replay_wal(&wal).await.unwrap();
        assert!(n > 0);
        assert!(store.get(&entity_id).await.unwrap().is_some());
    }
}

#[tokio::test]
async fn ten_entities_survive_crash() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("wal");
    std::fs::create_dir_all(&wal).unwrap();

    let mut ids = Vec::new();
    {
        let store = create_store(wal.to_str().unwrap());
        for i in 0..10 {
            let octad = store
                .create(doc(&format!("E{i}"), &format!("B{i}")))
                .await
                .unwrap();
            ids.push(octad.id);
        }
        // Crash
    }

    {
        let store = create_store(wal.to_str().unwrap());
        let n: usize = store.replay_wal(&wal).await.unwrap();
        assert_eq!(n, 10);
        for id in &ids {
            assert!(store.get(id).await.unwrap().is_some(), "{id} missing");
        }
    }
}

#[tokio::test]
async fn delete_survives_crash() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("wal");
    std::fs::create_dir_all(&wal).unwrap();

    let entity_id;
    {
        let store = create_store(wal.to_str().unwrap());
        let octad = store.create(doc("Delete Me", "Gone")).await.unwrap();
        entity_id = octad.id;
        store.delete(&entity_id).await.unwrap();
        // Crash
    }

    {
        let store = create_store(wal.to_str().unwrap());
        let _n: usize = store.replay_wal(&wal).await.unwrap();
        assert!(
            store.get(&entity_id).await.unwrap().is_none(),
            "Should stay deleted"
        );
    }
}

#[tokio::test]
async fn empty_wal_clean_start() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("wal");
    std::fs::create_dir_all(&wal).unwrap();

    let store = create_store(wal.to_str().unwrap());
    let n: usize = store.replay_wal(&wal).await.unwrap();
    assert_eq!(n, 0);
}

fn append_uncommitted(
    wal: &Path,
    id: &OctadId,
    operation: verisim_wal::WalOperation,
    payload: Vec<u8>,
) {
    use verisim_wal::{WalEntry, WalModality, WalWriter};
    let mut writer = WalWriter::open(wal, verisim_wal::SyncMode::Fsync).unwrap();
    writer
        .append(WalEntry {
            sequence: 0,
            timestamp: verisim_time::Timestamp::now(),
            operation,
            modality: WalModality::All,
            entity_id: id.as_str().to_owned(),
            payload,
        })
        .unwrap();
}

#[tokio::test]
async fn interrupted_delete_after_committed_insert_refuses_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("wal");
    let id = {
        let store = create_store(wal.to_str().unwrap());
        store.create(doc("Keep", "Original")).await.unwrap().id
    };

    append_uncommitted(&wal, &id, verisim_wal::WalOperation::Delete, vec![]);
    let restarted = create_store(wal.to_str().unwrap());
    let error = restarted.replay_wal(&wal).await.unwrap_err();
    assert!(error.to_string().contains("uncommitted WAL"), "{error}");
    assert!(
        restarted.status(&id).await.unwrap().is_none(),
        "failed recovery must not publish a reconstructed registry"
    );
}

#[tokio::test]
async fn interrupted_update_after_committed_insert_refuses_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("wal");
    let id = {
        let store = create_store(wal.to_str().unwrap());
        store
            .create(doc("Original", "Original body"))
            .await
            .unwrap()
            .id
    };

    let pending = OctadInput {
        spatial: Some(OctadSpatialInput {
            latitude: 51.5,
            longitude: -0.12,
            altitude: None,
            geometry_type: None,
            srid: None,
            properties: HashMap::new(),
        }),
        ..Default::default()
    };
    append_uncommitted(
        &wal,
        &id,
        verisim_wal::WalOperation::Update,
        serde_json::to_vec(&pending).unwrap(),
    );

    let restarted = create_store(wal.to_str().unwrap());
    let error = restarted.replay_wal(&wal).await.unwrap_err();
    assert!(error.to_string().contains("uncommitted WAL"), "{error}");
    assert!(restarted.status(&id).await.unwrap().is_none());
}

#[tokio::test]
async fn committed_update_replays_version_and_accumulated_modality_presence() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("wal");
    let id = {
        let store = create_store(wal.to_str().unwrap());
        let entity = store
            .create(doc("Original", "Original body"))
            .await
            .unwrap();
        let update = OctadInput {
            spatial: Some(OctadSpatialInput {
                latitude: 51.5,
                longitude: -0.12,
                altitude: None,
                geometry_type: None,
                srid: None,
                properties: HashMap::new(),
            }),
            ..Default::default()
        };
        store.update(&entity.id, update).await.unwrap();
        entity.id
    };

    let restarted = create_store(wal.to_str().unwrap());
    assert_eq!(restarted.replay_wal(&wal).await.unwrap(), 1);
    let status = restarted.status(&id).await.unwrap().unwrap();
    assert_eq!(status.version, 2);
    assert!(status.modality_status.document);
    assert!(status.modality_status.spatial);
    assert!(status.modality_status.temporal);
}

fn vector(embedding: Vec<f32>) -> OctadInput {
    OctadInput {
        vector: Some(OctadVectorInput {
            embedding,
            model: None,
        }),
        ..doc("Vector", "body")
    }
}

/// A store whose vector dimension matches the inputs above.
fn create_vector_store(wal: &Path) -> TestStore {
    InMemoryOctadStore::new(
        OctadConfig {
            vector_dimension: 3,
            ..Default::default()
        },
        Arc::new(SimpleGraphStore::new()),
        Arc::new(BruteForceVectorStore::new(3, DistanceMetric::Cosine)),
        Arc::new(TantivyDocumentStore::in_memory().unwrap()),
        Arc::new(InMemoryTensorStore::new()),
        Arc::new(InMemorySemanticStore::new()),
        Arc::new(InMemoryVersionStore::new()),
        Arc::new(verisim_provenance::InMemoryProvenanceStore::new()),
        Arc::new(verisim_spatial::InMemorySpatialStore::new()),
    )
    .with_wal(wal, verisim_wal::SyncMode::Fsync)
    .expect("WAL init")
}

#[tokio::test]
async fn a_rejected_write_does_not_stop_the_store_from_restarting() {
    let bad_tensor = OctadInput {
        tensor: Some(OctadTensorInput {
            shape: vec![2, 2],
            data: vec![1.0],
        }),
        ..doc("Bad tensor", "body")
    };
    let bad_place = OctadInput {
        spatial: Some(OctadSpatialInput {
            latitude: 123.0,
            longitude: 0.0,
            altitude: None,
            geometry_type: None,
            srid: None,
            properties: HashMap::new(),
        }),
        ..doc("Bad place", "body")
    };
    for (what, bad) in [
        ("wrong dimension", vector(vec![1.0])),
        ("infinite component", vector(vec![1.0, f32::INFINITY, 0.0])),
        ("tensor shape", bad_tensor),
        ("latitude", bad_place),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("wal");
        let id = {
            let store = create_vector_store(&wal);
            let id = store.create(doc("Keep", "body")).await.unwrap().id;
            assert!(store.create(bad.clone()).await.is_err(), "create: {what}");
            assert!(store.update(&id, bad).await.is_err(), "update: {what}");
            let kept = store.get(&id).await.unwrap().unwrap();
            assert_eq!(
                kept.document.unwrap().title,
                "Keep",
                "a refused update must change nothing: {what}"
            );
            id
        };
        let restarted = create_vector_store(&wal);
        let recovered = restarted.replay_wal(&wal).await;
        assert_eq!(recovered.unwrap_or_else(|e| panic!("{what}: {e}")), 1);
        assert!(restarted.status(&id).await.unwrap().is_some());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_updates_of_one_entity_all_apply_and_recover() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("wal");
    let store = Arc::new(create_store(wal.to_str().unwrap()));
    let id = store.create(doc("v1", "body")).await.unwrap().id;

    let tasks: Vec<_> = (0..16)
        .map(|n| {
            let (store, id) = (Arc::clone(&store), id.clone());
            tokio::spawn(async move { store.update(&id, doc(&format!("u{n}"), "body")).await })
        })
        .collect();
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    drop(store);

    let restarted = create_store(wal.to_str().unwrap());
    assert_eq!(restarted.replay_wal(&wal).await.unwrap(), 1);
    assert_eq!(restarted.status(&id).await.unwrap().unwrap().version, 17);
}

#[tokio::test]
async fn writes_after_a_crash_in_mid_append_survive_the_next_restart() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("wal");
    let first = {
        let store = create_store(wal.to_str().unwrap());
        store.create(doc("First", "body")).await.unwrap().id
    };
    let segment = std::fs::read_dir(&wal)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut bytes = std::fs::read(&segment).unwrap();
    bytes.extend_from_slice(&[200, 0, 0, 0, 1, 2, 3]);
    std::fs::write(&segment, bytes).unwrap();

    let second = {
        let store = create_store(wal.to_str().unwrap());
        assert_eq!(store.replay_wal(&wal).await.unwrap(), 1);
        store.create(doc("Second", "body")).await.unwrap().id
    };

    let store = create_store(wal.to_str().unwrap());
    assert_eq!(store.replay_wal(&wal).await.unwrap(), 2);
    for id in [first, second] {
        assert!(store.status(&id).await.unwrap().is_some());
    }
}
