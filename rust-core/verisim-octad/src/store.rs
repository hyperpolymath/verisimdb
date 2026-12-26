// SPDX-License-Identifier: MPL-2.0
//! In-memory OctadStore implementation
//!
//! Coordinates all eight modality stores (octad) for unified entity management.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{debug, info, instrument};
use verisim_time::Timestamp;

use crate::transaction::{IsolationLevel, LockType, TransactionManager};
use crate::{
    Coordinates, Document, DocumentStore, Embedding, GeometryType, GraphEdge, GraphNode,
    GraphObject, GraphStore, ModalityStatus, Octad, OctadConfig, OctadDocumentInput, OctadError,
    OctadGraphInput, OctadId, OctadInput, OctadProvenanceInput, OctadSemanticInput,
    OctadSpatialInput, OctadStatus, OctadStore, OctadTensorInput, OctadVectorInput, Provenance,
    ProvenanceEventType, ProvenanceStore, SemanticAnnotation, SemanticStore, SemanticValue,
    SpatialData, SpatialStore, TemporalStore, Tensor, TensorStore, VectorStore,
};
use verisim_tensor::DType;
use verisim_wal::{SyncMode, WalEntry, WalModality, WalOperation, WalWriter};

/// Number of write locks shared out among the entities.
const WRITE_LOCKS: usize = 256;

/// The annotation stored for an entity's semantic input.
fn semantic_annotation(id: &OctadId, input: &OctadSemanticInput) -> SemanticAnnotation {
    let properties = input
        .properties
        .iter()
        .map(|(key, value)| {
            let value = SemanticValue::TypedLiteral {
                value: value.clone(),
                datatype: "https://www.w3.org/2001/XMLSchema#string".to_string(),
            };
            (key.clone(), value)
        })
        .collect();
    SemanticAnnotation {
        entity_id: id.as_str().to_string(),
        types: input.types.clone(),
        properties,
        provenance: Provenance::default(),
    }
}

/// Snapshot of a Octad for versioning
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OctadSnapshot {
    pub id: OctadId,
    pub input: OctadInput,
    pub modality_status: ModalityStatus,
    pub timestamp: Timestamp,
}

/// In-memory implementation of OctadStore
///
/// This store coordinates all eight modality stores (octad), ensuring
/// cross-modal consistency when entities are created, updated, or deleted.
/// Write operations (create/update/delete) are wrapped in ACID transactions
/// via the [`TransactionManager`], guaranteeing atomicity across all modalities.
pub struct InMemoryOctadStore<G, V, D, T, S, R, P, L>
where
    G: GraphStore,
    V: VectorStore,
    D: DocumentStore,
    T: TensorStore,
    S: SemanticStore,
    R: TemporalStore<Data = OctadSnapshot>,
    P: ProvenanceStore,
    L: SpatialStore,
{
    config: OctadConfig,
    /// Octad status registry
    octads: Arc<RwLock<HashMap<String, OctadStatus>>>,
    /// ACID transaction manager for cross-modality atomicity
    txn_manager: Arc<TransactionManager>,
    /// Serialises writes to one entity. Its WAL intent and commit marker must be
    /// adjacent, or recovery cannot pair them and refuses the whole log. An
    /// entity always maps to the same lock; unrelated ones rarely share one.
    write_locks: Arc<[tokio::sync::Mutex<()>; WRITE_LOCKS]>,
    /// Optional write-ahead log for crash recovery.
    /// When present, all modality writes are logged before execution.
    wal: Option<Arc<tokio::sync::Mutex<WalWriter>>>,
    /// Graph store
    graph: Arc<G>,
    /// Vector store
    vector: Arc<V>,
    /// Document store
    document: Arc<D>,
    /// Tensor store
    tensor: Arc<T>,
    /// Semantic store
    semantic: Arc<S>,
    /// Temporal (versioning) store
    temporal: Arc<R>,
    /// Provenance (lineage tracking) store
    provenance: Arc<P>,
    /// Spatial (geospatial) store
    spatial: Arc<L>,
}

impl<G, V, D, T, S, R, P, L> InMemoryOctadStore<G, V, D, T, S, R, P, L>
where
    G: GraphStore,
    V: VectorStore,
    D: DocumentStore,
    T: TensorStore,
    S: SemanticStore,
    R: TemporalStore<Data = OctadSnapshot>,
    P: ProvenanceStore,
    L: SpatialStore,
{
    /// Create a new in-memory octad store with all eight modality stores.
    ///
    /// Automatically creates a [`TransactionManager`] to provide ACID
    /// guarantees across all modality writes.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: OctadConfig,
        graph: Arc<G>,
        vector: Arc<V>,
        document: Arc<D>,
        tensor: Arc<T>,
        semantic: Arc<S>,
        temporal: Arc<R>,
        provenance: Arc<P>,
        spatial: Arc<L>,
    ) -> Self {
        Self {
            config,
            octads: Arc::new(RwLock::new(HashMap::new())),
            txn_manager: Arc::new(TransactionManager::new()),
            write_locks: Arc::new(std::array::from_fn(|_| tokio::sync::Mutex::new(()))),
            wal: None,
            graph,
            vector,
            document,
            tensor,
            semantic,
            temporal,
            provenance,
            spatial,
        }
    }

    /// Enable write-ahead logging for crash recovery.
    ///
    /// When enabled, all modality writes are recorded to the WAL before
    /// being applied to the stores. On crash, the WAL can be replayed to
    /// recover PENDING operations.
    ///
    /// # Arguments
    ///
    /// * `wal_dir` - Directory for WAL segment files (created if absent).
    /// * `sync_mode` - Controls fsync behavior (Fsync, Periodic, or Async).
    pub fn with_wal(
        mut self,
        wal_dir: impl AsRef<std::path::Path>,
        sync_mode: SyncMode,
    ) -> Result<Self, OctadError> {
        let writer =
            WalWriter::open(wal_dir, sync_mode).map_err(|e| OctadError::ModalityError {
                modality: "wal".to_string(),
                message: format!("Failed to open WAL: {e}"),
            })?;
        self.wal = Some(Arc::new(tokio::sync::Mutex::new(writer)));
        Ok(self)
    }

    /// Wait for exclusive write access to one entity.
    async fn lock_entity(&self, id: &OctadId) -> tokio::sync::MutexGuard<'_, ()> {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        id.as_str().hash(&mut hasher);
        let slot = hasher.finish() % WRITE_LOCKS as u64;
        self.write_locks[slot as usize].lock().await
    }

    /// Refuse input that a modality would reject, before the WAL intent is
    /// written. Rejected later, it leaves the entity half written and an intent
    /// without a commit, after which the store cannot be recovered.
    ///
    /// Returns the WAL payload.
    async fn check_input(&self, id: &OctadId, input: &OctadInput) -> Result<Vec<u8>, OctadError> {
        let invalid = |message: String| Err(OctadError::ValidationError(message));
        if let Some(vector) = &input.vector {
            if vector.embedding.len() != self.config.vector_dimension {
                return invalid(format!(
                    "Vector dimension mismatch: expected {}, got {}",
                    self.config.vector_dimension,
                    vector.embedding.len()
                ));
            }
            // JSON has no infinity or NaN: the WAL would hold `null` instead.
            if let Some(at) = vector.embedding.iter().position(|x| !x.is_finite()) {
                return invalid(format!("Vector component {at} is not a finite number"));
            }
        }
        if let Some(tensor) = &input.tensor {
            let expected = tensor
                .shape
                .iter()
                .try_fold(1usize, |size, axis| size.checked_mul(*axis));
            if expected != Some(tensor.data.len()) {
                return invalid(format!(
                    "Tensor data length {} does not match shape {:?}",
                    tensor.data.len(),
                    tensor.shape
                ));
            }
            if let Some(at) = tensor.data.iter().position(|x| !x.is_finite()) {
                return invalid(format!("Tensor element {at} is not a finite number"));
            }
        }
        if let Some(spatial) = &input.spatial {
            Coordinates::new(spatial.latitude, spatial.longitude, spatial.altitude)
                .map_err(|e| OctadError::ValidationError(e.to_string()))?;
        }
        if let Some(semantic) = &input.semantic {
            let violations = self
                .semantic
                .validate(&semantic_annotation(id, semantic))
                .await
                .map_err(|e| OctadError::ModalityError {
                    modality: "semantic".to_string(),
                    message: e.to_string(),
                })?;
            if !violations.is_empty() {
                return invalid(violations.join("; "));
            }
        }
        serde_json::to_vec(input)
            .map_err(|e| OctadError::ValidationError(format!("Input cannot be logged: {e}")))
    }

    /// Record in the WAL that the pending operation on this entity is complete.
    ///
    /// Until this succeeds the write is not durable, so its failure must reach
    /// the caller.
    async fn wal_commit(&self, entity_id: &str) -> Result<(), OctadError> {
        self.wal_append(
            WalOperation::Checkpoint,
            WalModality::All,
            entity_id,
            b"COMMITTED",
        )
        .await?;
        self.wal_checkpoint().await
    }

    /// Access the transaction manager for diagnostics or external coordination.
    pub fn transaction_manager(&self) -> &Arc<TransactionManager> {
        &self.txn_manager
    }

    /// Write a WAL entry if WAL is enabled. Returns Ok(()) if WAL is disabled.
    async fn wal_append(
        &self,
        operation: WalOperation,
        modality: WalModality,
        entity_id: &str,
        payload: &[u8],
    ) -> Result<(), OctadError> {
        if let Some(ref wal) = self.wal {
            let entry = WalEntry {
                sequence: 0, // Assigned by the writer
                timestamp: Timestamp::now(),
                operation,
                modality,
                entity_id: entity_id.to_string(),
                payload: payload.to_vec(),
            };
            let mut writer = wal.lock().await;
            writer
                .append(entry)
                .map_err(|e| OctadError::ModalityError {
                    modality: "wal".to_string(),
                    message: format!("WAL append failed: {e}"),
                })?;
        }
        Ok(())
    }

    /// Write a WAL checkpoint marker if WAL is enabled.
    async fn wal_checkpoint(&self) -> Result<(), OctadError> {
        if let Some(ref wal) = self.wal {
            let mut writer = wal.lock().await;
            writer.checkpoint().map_err(|e| OctadError::ModalityError {
                modality: "wal".to_string(),
                message: format!("WAL checkpoint failed: {e}"),
            })?;
        }
        Ok(())
    }

    /// Rebuild the status registry from fully committed WAL operations.
    ///
    /// A COMMITTED marker confirms only the immediately preceding pending
    /// operation for the same entity. In particular, an old commit must never
    /// make a later, interrupted update or delete appear committed.
    ///
    /// Refuse recovery when a pending operation has no commit marker: a
    /// persistent modality write could have occurred before the crash, so
    /// silently serving the prior status would conceal cross-modal damage.
    /// Recovery does not repair or roll back partially persisted modality data.
    ///
    /// This is an index rebuild, not a general transaction redo/undo engine.
    /// The WAL must retain complete history until a durable snapshot exists.
    /// Call during startup, after loading persistent modality stores and before
    /// accepting writes. `wal_dir` identifies the directory of WAL segments to read.
    ///
    /// Returns the number of live entities in the rebuilt registry, excluding
    /// committed deletions. A missing WAL directory returns zero without changing
    /// the registry. Otherwise, successful validation replaces the entire registry
    /// and writes a checkpoint if this store has WAL enabled. Updates retain the
    /// creation time, increment the version and accumulate modality presence.
    ///
    /// # Errors
    ///
    /// Returns `OctadError::ConsistencyViolation` for overlapping or uncommitted
    /// intents, commits without intents, invalid committed insert/update payloads,
    /// duplicate live inserts, updates/deletes of absent entities or version overflow.
    /// Returns `OctadError::ModalityError` for WAL reader or checkpoint failures.
    /// Reader and validation failures leave the registry unchanged; checkpoint
    /// failures occur after its replacement. A damaged WAL is such a failure; only
    /// an unreadable end of the last segment is tolerated, because that is an
    /// append the crash interrupted before it was acknowledged.
    pub async fn replay_wal(
        &self,
        wal_dir: impl AsRef<std::path::Path>,
    ) -> Result<usize, OctadError> {
        use verisim_wal::WalReader;

        /// Derive modality presence from supplied fields, always including temporal.
        fn presence_from_input(input: &OctadInput) -> ModalityStatus {
            ModalityStatus {
                graph: input.graph.is_some(),
                vector: input.vector.is_some(),
                tensor: input.tensor.is_some(),
                semantic: input.semantic.is_some(),
                document: input.document.is_some(),
                temporal: true,
                provenance: input.provenance.is_some(),
                spatial: input.spatial.is_some(),
            }
        }

        /// Add modality presence flags without clearing any existing flags.
        fn extend_presence(existing: &mut ModalityStatus, added: &ModalityStatus) {
            existing.graph |= added.graph;
            existing.vector |= added.vector;
            existing.tensor |= added.tensor;
            existing.semantic |= added.semantic;
            existing.document |= added.document;
            existing.temporal |= added.temporal;
            existing.provenance |= added.provenance;
            existing.spatial |= added.spatial;
        }

        let reader = match WalReader::open(&wal_dir) {
            Ok(reader) => reader,
            Err(verisim_wal::WalError::DirectoryNotFound(_)) => {
                info!("No WAL directory found — clean start");
                return Ok(0);
            }
            Err(error) => {
                return Err(OctadError::ModalityError {
                    modality: "wal".to_string(),
                    message: format!("Failed to open WAL reader: {error}"),
                });
            }
        };

        // Per-entity pending operations are paired with their own COMMITTED
        // marker in WAL order; global empty checkpoints do not commit writes.
        let mut pending: HashMap<String, (WalOperation, Vec<u8>, Timestamp)> = HashMap::new();
        let mut reconstructed: HashMap<String, OctadStatus> = HashMap::new();
        let mut committed_count = 0usize;

        for entry in reader
            .replay_verified()
            .map_err(|error| OctadError::ModalityError {
                modality: "wal".to_string(),
                message: format!("WAL replay failed: {error}"),
            })?
        {
            match entry.operation {
                WalOperation::Insert | WalOperation::Update | WalOperation::Delete => {
                    if pending
                        .insert(
                            entry.entity_id.clone(),
                            (entry.operation, entry.payload, entry.timestamp),
                        )
                        .is_some()
                    {
                        return Err(OctadError::ConsistencyViolation(format!(
                            "Overlapping WAL intents for entity {} — cannot pair commits safely",
                            entry.entity_id
                        )));
                    }
                }
                WalOperation::Checkpoint if entry.payload == b"COMMITTED" => {
                    let (operation, payload, started_at) =
                        pending.remove(&entry.entity_id).ok_or_else(|| {
                            OctadError::ConsistencyViolation(format!(
                                "WAL commit without intent for entity {}",
                                entry.entity_id
                            ))
                        })?;
                    match operation {
                        WalOperation::Insert => {
                            let input: OctadInput =
                                serde_json::from_slice(&payload).map_err(|e| {
                                    OctadError::ConsistencyViolation(format!(
                                        "Invalid committed insert for entity {}: {e}",
                                        entry.entity_id
                                    ))
                                })?;
                            let status = OctadStatus {
                                id: OctadId::from(entry.entity_id.clone()),
                                created_at: started_at,
                                modified_at: entry.timestamp,
                                version: 1,
                                modality_status: presence_from_input(&input),
                            };
                            if reconstructed
                                .insert(entry.entity_id.clone(), status)
                                .is_some()
                            {
                                return Err(OctadError::ConsistencyViolation(format!(
                                    "Duplicate WAL insertion for live entity {}",
                                    entry.entity_id
                                )));
                            }
                        }
                        WalOperation::Update => {
                            let input: OctadInput =
                                serde_json::from_slice(&payload).map_err(|e| {
                                    OctadError::ConsistencyViolation(format!(
                                        "Invalid committed update for entity {}: {e}",
                                        entry.entity_id
                                    ))
                                })?;
                            let status =
                                reconstructed.get_mut(&entry.entity_id).ok_or_else(|| {
                                    OctadError::ConsistencyViolation(format!(
                                        "WAL update without existing entity {}",
                                        entry.entity_id
                                    ))
                                })?;
                            extend_presence(
                                &mut status.modality_status,
                                &presence_from_input(&input),
                            );
                            status.version = status.version.checked_add(1).ok_or_else(|| {
                                OctadError::ConsistencyViolation(format!(
                                    "Version overflow for entity {}",
                                    entry.entity_id
                                ))
                            })?;
                            status.modified_at = entry.timestamp;
                        }
                        WalOperation::Delete => {
                            if reconstructed.remove(&entry.entity_id).is_none() {
                                return Err(OctadError::ConsistencyViolation(format!(
                                    "WAL delete without existing entity {}",
                                    entry.entity_id
                                )));
                            }
                        }
                        WalOperation::Checkpoint => {
                            unreachable!("pending operations are mutations")
                        }
                    }
                    committed_count += 1;
                }
                WalOperation::Checkpoint => {
                    // Empty global checkpoint: not an entity-level commit.
                }
            }
        }

        if !pending.is_empty() {
            let mut entity_ids: Vec<_> = pending.keys().cloned().collect();
            entity_ids.sort();
            tracing::error!(
                ?entity_ids,
                "WAL contains uncommitted intents; partial modality persistence is possible"
            );
            return Err(OctadError::ConsistencyViolation(format!(
                "{} uncommitted WAL operation(s); manual reconciliation required",
                pending.len()
            )));
        }

        let recovered = reconstructed.len();
        *self.octads.write().await = reconstructed;
        self.wal_checkpoint().await?;
        info!(recovered, committed_count, "WAL replay complete");
        Ok(recovered)
    }

    /// Perform a graceful shutdown: write a final WAL checkpoint and log metrics.
    ///
    /// Call this before process exit to ensure all in-flight operations are
    /// checkpointed. Persistent modality stores (redb) flush automatically on
    /// drop, but the WAL needs an explicit final checkpoint to mark the clean
    /// shutdown boundary.
    pub async fn graceful_shutdown(&self) -> Result<(), OctadError> {
        info!("VeriSimDB: graceful shutdown initiated");

        // Write final WAL checkpoint
        self.wal_checkpoint().await?;

        // Log final state
        let octads = self.octads.read().await;
        info!(
            entity_count = octads.len(),
            "VeriSimDB: shutdown complete — {} entities checkpointed",
            octads.len()
        );

        Ok(())
    }

    /// Access the provenance store for direct queries.
    pub fn provenance_store(&self) -> &Arc<P> {
        &self.provenance
    }

    /// Access the spatial store for direct queries.
    pub fn spatial_store(&self) -> &Arc<L> {
        &self.spatial
    }

    /// Access the graph store for direct queries.
    pub fn graph_store(&self) -> &Arc<G> {
        &self.graph
    }

    /// Access the temporal store for direct queries.
    pub fn temporal_store(&self) -> &Arc<R> {
        &self.temporal
    }

    /// Process graph input for a octad
    async fn process_graph(
        &self,
        id: &OctadId,
        input: &OctadGraphInput,
    ) -> Result<GraphNode, OctadError> {
        let node = GraphNode::new(id.to_iri(&self.config.base_iri));

        for (predicate, target_id) in &input.relationships {
            let edge = GraphEdge {
                subject: node.clone(),
                predicate: GraphNode::new(format!("{}/{}", self.config.base_iri, predicate)),
                object: GraphObject::Node(GraphNode::new(format!(
                    "{}/{}",
                    self.config.base_iri, target_id
                ))),
            };
            self.graph
                .insert(&edge)
                .await
                .map_err(|e| OctadError::ModalityError {
                    modality: "graph".to_string(),
                    message: e.to_string(),
                })?;
        }

        debug!(id = %id, relationships = input.relationships.len(), "Graph modality populated");
        Ok(node)
    }

    /// Process vector input for a octad
    async fn process_vector(
        &self,
        id: &OctadId,
        input: &OctadVectorInput,
    ) -> Result<Embedding, OctadError> {
        if input.embedding.len() != self.config.vector_dimension {
            return Err(OctadError::ValidationError(format!(
                "Vector dimension mismatch: expected {}, got {}",
                self.config.vector_dimension,
                input.embedding.len()
            )));
        }

        let embedding = Embedding::new(id.as_str(), input.embedding.clone());
        self.vector
            .upsert(&embedding)
            .await
            .map_err(|e| OctadError::ModalityError {
                modality: "vector".to_string(),
                message: e.to_string(),
            })?;

        debug!(id = %id, dimension = input.embedding.len(), "Vector modality populated");
        Ok(embedding)
    }

    /// Process document input for a octad
    async fn process_document(
        &self,
        id: &OctadId,
        input: &OctadDocumentInput,
    ) -> Result<Document, OctadError> {
        let mut doc = Document::new(id.as_str(), &input.title, &input.body);
        for (key, value) in &input.fields {
            doc = doc.with_field(key, value);
        }

        self.document
            .index(&doc)
            .await
            .map_err(|e| OctadError::ModalityError {
                modality: "document".to_string(),
                message: e.to_string(),
            })?;
        self.document
            .commit()
            .await
            .map_err(|e| OctadError::ModalityError {
                modality: "document".to_string(),
                message: e.to_string(),
            })?;

        debug!(id = %id, title = %input.title, "Document modality populated");
        Ok(doc)
    }

    /// Process tensor input for a octad
    async fn process_tensor(
        &self,
        id: &OctadId,
        input: &OctadTensorInput,
    ) -> Result<Tensor, OctadError> {
        let tensor =
            Tensor::new(id.as_str(), input.shape.clone(), input.data.clone()).map_err(|e| {
                OctadError::ModalityError {
                    modality: "tensor".to_string(),
                    message: e.to_string(),
                }
            })?;

        self.tensor
            .put(&tensor)
            .await
            .map_err(|e| OctadError::ModalityError {
                modality: "tensor".to_string(),
                message: e.to_string(),
            })?;

        debug!(id = %id, shape = ?input.shape, "Tensor modality populated");
        Ok(tensor)
    }

    /// Process semantic input for a octad
    async fn process_semantic(
        &self,
        id: &OctadId,
        input: &OctadSemanticInput,
    ) -> Result<SemanticAnnotation, OctadError> {
        let annotation = semantic_annotation(id, input);

        self.semantic
            .annotate(&annotation)
            .await
            .map_err(|e| OctadError::ModalityError {
                modality: "semantic".to_string(),
                message: e.to_string(),
            })?;

        debug!(id = %id, types = ?input.types, "Semantic modality populated");
        Ok(annotation)
    }

    /// Process provenance input for a octad — records a lineage event
    async fn process_provenance(
        &self,
        id: &OctadId,
        input: &OctadProvenanceInput,
    ) -> Result<u64, OctadError> {
        let event_type = match input.event_type.to_lowercase().as_str() {
            "created" => ProvenanceEventType::Created,
            "modified" => ProvenanceEventType::Modified,
            "imported" => ProvenanceEventType::Imported,
            "normalized" => ProvenanceEventType::Normalized,
            "drift_repaired" => ProvenanceEventType::DriftRepaired,
            "deleted" => ProvenanceEventType::Deleted,
            "merged" => ProvenanceEventType::Merged,
            other => ProvenanceEventType::Custom(other.to_string()),
        };

        self.provenance
            .record_event(
                id.as_str(),
                event_type,
                &input.actor,
                input.source.clone(),
                &input.description,
            )
            .await
            .map_err(|e| OctadError::ModalityError {
                modality: "provenance".to_string(),
                message: e.to_string(),
            })?;

        let chain = self.provenance.get_chain(id.as_str()).await.map_err(|e| {
            OctadError::ModalityError {
                modality: "provenance".to_string(),
                message: e.to_string(),
            }
        })?;

        debug!(id = %id, chain_length = chain.len(), "Provenance modality populated");
        Ok(chain.len() as u64)
    }

    /// Process spatial input for a octad — indexes geospatial data
    async fn process_spatial(
        &self,
        id: &OctadId,
        input: &OctadSpatialInput,
    ) -> Result<SpatialData, OctadError> {
        let coordinates = Coordinates::new(input.latitude, input.longitude, input.altitude)
            .map_err(|e| OctadError::ValidationError(e.to_string()))?;

        let geometry_type = match input.geometry_type.as_deref() {
            Some("LineString") => GeometryType::LineString,
            Some("Polygon") => GeometryType::Polygon,
            Some("MultiPoint") => GeometryType::MultiPoint,
            Some("MultiPolygon") => GeometryType::MultiPolygon,
            _ => GeometryType::Point,
        };

        let srid = input.srid.unwrap_or(4326);

        let mut data = SpatialData::with_geometry(coordinates, geometry_type, srid);
        data.properties = input.properties.clone();

        self.spatial
            .index(id.as_str(), data.clone())
            .await
            .map_err(|e| OctadError::ModalityError {
                modality: "spatial".to_string(),
                message: e.to_string(),
            })?;

        debug!(id = %id, lat = input.latitude, lon = input.longitude, "Spatial modality populated");
        Ok(data)
    }

    /// Roll back modality writes that succeeded before a failure.
    ///
    /// Called when a `create()` operation partially succeeded — some modalities
    /// were written before an error occurred. This method deletes the data that
    /// was already written to restore consistency.
    async fn rollback_create(&self, id: &OctadId, written_modalities: &ModalityStatus) {
        if written_modalities.vector {
            self.vector.delete(id.as_str()).await.ok();
        }
        if written_modalities.document {
            self.document.delete(id.as_str()).await.ok();
            self.document.commit().await.ok();
        }
        if written_modalities.tensor {
            self.tensor.delete(id.as_str()).await.ok();
        }
        // Graph and semantic don't have simple delete-by-id,
        // but for atomicity we must attempt cleanup. The in-memory
        // stores will GC orphaned data on next compaction.
        debug!(id = %id, "Rolled back partially written modalities");
    }

    /// Create a snapshot for versioning
    fn create_snapshot(
        &self,
        id: &OctadId,
        input: &OctadInput,
        status: &ModalityStatus,
    ) -> OctadSnapshot {
        OctadSnapshot {
            id: id.clone(),
            input: input.clone(),
            modality_status: status.clone(),
            timestamp: Timestamp::now(),
        }
    }

    /// Create an octad under the given key (the body of `create` and
    /// `create_with_id`; the caller holds the entity's write lock and has settled
    /// that the key is free).
    async fn create_entity(&self, id: OctadId, input: OctadInput) -> Result<Octad, OctadError> {
        let now = Timestamp::now();
        let entity_id_str = id.as_str().to_string();
        let input_payload = self.check_input(&id, &input).await?;

        // Begin ACID transaction — acquire exclusive locks on all requested
        // modalities before writing, ensuring atomicity across the octad.
        let txn_id = self.txn_manager.begin(IsolationLevel::ReadCommitted).await;

        // Acquire locks for all modalities that will be written.
        // This prevents concurrent writes to the same entity from interleaving.
        let modality_names: Vec<&str> = [
            input.graph.as_ref().map(|_| "graph"),
            input.vector.as_ref().map(|_| "vector"),
            input.document.as_ref().map(|_| "document"),
            input.tensor.as_ref().map(|_| "tensor"),
            input.semantic.as_ref().map(|_| "semantic"),
            input.provenance.as_ref().map(|_| "provenance"),
            input.spatial.as_ref().map(|_| "spatial"),
            Some("temporal"), // Always written (version snapshot)
        ]
        .into_iter()
        .flatten()
        .collect();

        for modality in &modality_names {
            if let Err(e) = self
                .txn_manager
                .acquire_lock(txn_id, &entity_id_str, modality, LockType::Exclusive)
                .await
            {
                self.txn_manager.rollback(txn_id).await.ok();
                return Err(OctadError::ConsistencyViolation(format!(
                    "Failed to acquire lock on {modality}: {e}"
                )));
            }
        }

        // Write PENDING intent to WAL before any modality writes, once nothing but
        // a storage failure can stop them.
        if let Err(e) = self
            .wal_append(
                WalOperation::Insert,
                WalModality::All,
                &entity_id_str,
                &input_payload,
            )
            .await
        {
            self.txn_manager.rollback(txn_id).await.ok();
            return Err(e);
        }

        // Track which modalities have been successfully written so we can
        // roll back on partial failure.
        let mut modality_status = ModalityStatus::default();

        // Process each modality — on failure, rollback everything
        let mut graph_node = None;
        if let Some(ref graph_input) = input.graph {
            match self.process_graph(&id, graph_input).await {
                Ok(node) => {
                    graph_node = Some(node);
                    modality_status.graph = true;
                    self.txn_manager
                        .record_undo(txn_id, &entity_id_str, "graph", None, 0)
                        .await
                        .ok();
                }
                Err(e) => {
                    self.rollback_create(&id, &modality_status).await;
                    self.txn_manager.rollback(txn_id).await.ok();
                    return Err(e);
                }
            }
        }

        let mut embedding = None;
        if let Some(ref vector_input) = input.vector {
            match self.process_vector(&id, vector_input).await {
                Ok(emb) => {
                    embedding = Some(emb);
                    modality_status.vector = true;
                    self.txn_manager
                        .record_undo(txn_id, &entity_id_str, "vector", None, 0)
                        .await
                        .ok();
                }
                Err(e) => {
                    self.rollback_create(&id, &modality_status).await;
                    self.txn_manager.rollback(txn_id).await.ok();
                    return Err(e);
                }
            }
        }

        let mut document = None;
        if let Some(ref doc_input) = input.document {
            match self.process_document(&id, doc_input).await {
                Ok(doc) => {
                    document = Some(doc);
                    modality_status.document = true;
                    self.txn_manager
                        .record_undo(txn_id, &entity_id_str, "document", None, 0)
                        .await
                        .ok();
                }
                Err(e) => {
                    self.rollback_create(&id, &modality_status).await;
                    self.txn_manager.rollback(txn_id).await.ok();
                    return Err(e);
                }
            }
        }

        let mut tensor = None;
        if let Some(ref tensor_input) = input.tensor {
            match self.process_tensor(&id, tensor_input).await {
                Ok(t) => {
                    tensor = Some(t);
                    modality_status.tensor = true;
                    self.txn_manager
                        .record_undo(txn_id, &entity_id_str, "tensor", None, 0)
                        .await
                        .ok();
                }
                Err(e) => {
                    self.rollback_create(&id, &modality_status).await;
                    self.txn_manager.rollback(txn_id).await.ok();
                    return Err(e);
                }
            }
        }

        let mut semantic = None;
        if let Some(ref sem_input) = input.semantic {
            match self.process_semantic(&id, sem_input).await {
                Ok(ann) => {
                    semantic = Some(ann);
                    modality_status.semantic = true;
                    self.txn_manager
                        .record_undo(txn_id, &entity_id_str, "semantic", None, 0)
                        .await
                        .ok();
                }
                Err(e) => {
                    self.rollback_create(&id, &modality_status).await;
                    self.txn_manager.rollback(txn_id).await.ok();
                    return Err(e);
                }
            }
        }

        // Process provenance
        let mut provenance_chain_length = 0;
        if let Some(ref prov_input) = input.provenance {
            match self.process_provenance(&id, prov_input).await {
                Ok(chain_len) => {
                    provenance_chain_length = chain_len;
                    modality_status.provenance = true;
                    self.txn_manager
                        .record_undo(txn_id, &entity_id_str, "provenance", None, 0)
                        .await
                        .ok();
                }
                Err(e) => {
                    self.rollback_create(&id, &modality_status).await;
                    self.txn_manager.rollback(txn_id).await.ok();
                    return Err(e);
                }
            }
        }

        // Process spatial
        let mut spatial_data = None;
        if let Some(ref spatial_input) = input.spatial {
            match self.process_spatial(&id, spatial_input).await {
                Ok(data) => {
                    spatial_data = Some(data);
                    modality_status.spatial = true;
                    self.txn_manager
                        .record_undo(txn_id, &entity_id_str, "spatial", None, 0)
                        .await
                        .ok();
                }
                Err(e) => {
                    self.rollback_create(&id, &modality_status).await;
                    self.txn_manager.rollback(txn_id).await.ok();
                    return Err(e);
                }
            }
        }

        // Create version snapshot
        let snapshot = self.create_snapshot(&id, &input, &modality_status);
        let version = match self
            .temporal
            .append(id.as_str(), snapshot, "system", Some("Initial creation"))
            .await
        {
            Ok(v) => v,
            Err(e) => {
                self.rollback_create(&id, &modality_status).await;
                self.txn_manager.rollback(txn_id).await.ok();
                return Err(OctadError::ModalityError {
                    modality: "temporal".to_string(),
                    message: e.to_string(),
                });
            }
        };
        modality_status.temporal = true;

        // All modality writes succeeded — commit the transaction
        if let Err(e) = self.txn_manager.commit(txn_id).await {
            self.rollback_create(&id, &modality_status).await;
            return Err(OctadError::ConsistencyViolation(format!(
                "Transaction commit failed: {e}"
            )));
        }

        // Create status
        let status = OctadStatus {
            id: id.clone(),
            created_at: now,
            modified_at: now,
            version,
            modality_status: modality_status.clone(),
        };

        self.wal_commit(&entity_id_str).await?;

        // Store in registry
        self.octads
            .write()
            .await
            .insert(id.as_str().to_string(), status.clone());

        info!(id = %id, modalities = ?modality_status, "Created octad (transaction committed)");

        Ok(Octad {
            id,
            status,
            graph_node,
            embedding,
            tensor,
            semantic,
            document,
            version_count: 1,
            provenance_chain_length,
            spatial_data,
        })
    }

    /// The octad's outgoing graph relationships, as `(predicate, target)`.
    ///
    /// Written relationships become IRIs under `base_iri`; this strips that
    /// prefix again, so a relationship reads back as it was written.  An
    /// edge written by another path keeps its full IRI (or literal value).
    /// The graph keeps a set, so the result is sorted and has no repeats.
    pub async fn relationships(&self, id: &OctadId) -> Result<Vec<(String, String)>, OctadError> {
        let node = GraphNode::new(id.to_iri(&self.config.base_iri));
        let edges = self
            .graph
            .outgoing(&node)
            .await
            .map_err(|e| OctadError::ModalityError {
                modality: "graph".to_string(),
                message: e.to_string(),
            })?;
        let prefix = format!("{}/", self.config.base_iri);
        let local = |iri: &str| iri.strip_prefix(&prefix).unwrap_or(iri).to_string();
        let mut out: Vec<(String, String)> = edges
            .iter()
            .map(|edge| {
                let target = match &edge.object {
                    GraphObject::Node(n) => local(&n.iri),
                    GraphObject::Literal { value, .. } => value.clone(),
                };
                (local(&edge.predicate.iri), target)
            })
            .collect();
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// The octad's metadata: every key any write since the octad was created
    /// supplied, the latest value winning.  Metadata travels in the temporal
    /// snapshots, so it is exactly as durable as the version history.
    pub async fn metadata(&self, id: &OctadId) -> Result<HashMap<String, String>, OctadError> {
        let created_at = match self.octads.read().await.get(id.as_str()) {
            Some(status) => status.created_at,
            None => return Err(OctadError::NotFound(id.to_string())),
        };
        let history = self
            .temporal
            .history(id.as_str(), usize::MAX)
            .await
            .map_err(|e| OctadError::ModalityError {
                modality: "temporal".to_string(),
                message: e.to_string(),
            })?;
        let mut metadata = HashMap::new();
        // `history` is newest first; apply the oldest first so later writes win.
        for version in history.iter().rev() {
            if version.data.timestamp < created_at {
                continue;
            }
            for (k, v) in &version.data.input.metadata {
                metadata.insert(k.clone(), v.clone());
            }
        }
        Ok(metadata)
    }

    /// Load a complete Octad from all stores
    async fn load_octad(&self, id: &OctadId) -> Result<Option<Octad>, OctadError> {
        let octads = self.octads.read().await;
        let status = match octads.get(id.as_str()) {
            Some(s) => s.clone(),
            None => return Ok(None),
        };
        drop(octads);

        // Load each modality
        let graph_node = if status.modality_status.graph {
            Some(GraphNode::new(id.to_iri(&self.config.base_iri)))
        } else {
            None
        };

        let embedding = if status.modality_status.vector {
            self.vector
                .get(id.as_str())
                .await
                .map_err(|e| OctadError::ModalityError {
                    modality: "vector".to_string(),
                    message: e.to_string(),
                })?
        } else {
            None
        };

        let document = if status.modality_status.document {
            self.document
                .get(id.as_str())
                .await
                .map_err(|e| OctadError::ModalityError {
                    modality: "document".to_string(),
                    message: e.to_string(),
                })?
        } else {
            None
        };

        let tensor = if status.modality_status.tensor {
            self.tensor
                .get(id.as_str())
                .await
                .map_err(|e| OctadError::ModalityError {
                    modality: "tensor".to_string(),
                    message: e.to_string(),
                })?
        } else {
            None
        };

        let semantic = if status.modality_status.semantic {
            self.semantic
                .get_annotations(id.as_str())
                .await
                .map_err(|e| OctadError::ModalityError {
                    modality: "semantic".to_string(),
                    message: e.to_string(),
                })?
        } else {
            None
        };

        let version_count = self
            .temporal
            .history(id.as_str(), 1000)
            .await
            .map(|h| h.len() as u64)
            .unwrap_or(0);

        // Load provenance chain length
        let provenance_chain_length = if status.modality_status.provenance {
            self.provenance
                .get_chain(id.as_str())
                .await
                .map(|c| c.len() as u64)
                .unwrap_or(0)
        } else {
            0
        };

        // Load spatial data
        let spatial_data = if status.modality_status.spatial {
            self.spatial
                .get(id.as_str())
                .await
                .map_err(|e| OctadError::ModalityError {
                    modality: "spatial".to_string(),
                    message: e.to_string(),
                })?
        } else {
            None
        };

        Ok(Some(Octad {
            id: id.clone(),
            status,
            graph_node,
            embedding,
            tensor,
            semantic,
            document,
            version_count,
            provenance_chain_length,
            spatial_data,
        }))
    }
}

#[async_trait]
impl<G, V, D, T, S, R, P, L> OctadStore for InMemoryOctadStore<G, V, D, T, S, R, P, L>
where
    G: GraphStore + 'static,
    V: VectorStore + 'static,
    D: DocumentStore + 'static,
    T: TensorStore + 'static,
    S: SemanticStore + 'static,
    R: TemporalStore<Data = OctadSnapshot> + 'static,
    P: ProvenanceStore + 'static,
    L: SpatialStore + 'static,
{
    #[instrument(skip(self, input))]
    async fn create(&self, input: OctadInput) -> Result<Octad, OctadError> {
        let id = OctadId::generate();
        let _writing = self.lock_entity(&id).await;
        self.create_entity(id, input).await
    }

    #[instrument(skip(self, input))]
    async fn create_with_id(&self, id: OctadId, input: OctadInput) -> Result<Octad, OctadError> {
        // Two writers choosing the same key must not both pass the existence check.
        let _writing = self.lock_entity(&id).await;
        if self.octads.read().await.contains_key(id.as_str()) {
            return Err(OctadError::AlreadyExists(id.to_string()));
        }
        // A deleted octad leaves its history (and some modality data)
        // behind; reusing its key would graft that onto the new octad.
        let used =
            self.temporal
                .history(id.as_str(), 1)
                .await
                .map_err(|e| OctadError::ModalityError {
                    modality: "temporal".to_string(),
                    message: e.to_string(),
                })?;
        if !used.is_empty() {
            return Err(OctadError::AlreadyExists(format!("{id} (key used before)")));
        }
        self.create_entity(id, input).await
    }

    #[instrument(skip(self, input))]
    async fn update(&self, id: &OctadId, input: OctadInput) -> Result<Octad, OctadError> {
        let _writing = self.lock_entity(id).await;
        // Check if exists
        let existing = {
            let octads = self.octads.read().await;
            octads.get(id.as_str()).cloned()
        };

        let existing = existing.ok_or_else(|| OctadError::NotFound(id.to_string()))?;
        let now = Timestamp::now();
        let entity_id_str = id.as_str().to_string();
        let input_payload = self.check_input(id, &input).await?;

        // Begin ACID transaction for atomic update across all modalities
        let txn_id = self.txn_manager.begin(IsolationLevel::ReadCommitted).await;

        // Acquire exclusive locks on all modalities that will be written
        let modality_names: Vec<&str> = [
            input.graph.as_ref().map(|_| "graph"),
            input.vector.as_ref().map(|_| "vector"),
            input.document.as_ref().map(|_| "document"),
            input.tensor.as_ref().map(|_| "tensor"),
            input.semantic.as_ref().map(|_| "semantic"),
            input.provenance.as_ref().map(|_| "provenance"),
            input.spatial.as_ref().map(|_| "spatial"),
            Some("temporal"),
        ]
        .into_iter()
        .flatten()
        .collect();

        for modality in &modality_names {
            if let Err(e) = self
                .txn_manager
                .acquire_lock(txn_id, &entity_id_str, modality, LockType::Exclusive)
                .await
            {
                self.txn_manager.rollback(txn_id).await.ok();
                return Err(OctadError::ConsistencyViolation(format!(
                    "Failed to acquire lock on {modality}: {e}"
                )));
            }
        }

        // Write PENDING intent to WAL before any modality writes, once nothing but
        // a storage failure can stop them.
        if let Err(e) = self
            .wal_append(
                WalOperation::Update,
                WalModality::All,
                &entity_id_str,
                &input_payload,
            )
            .await
        {
            self.txn_manager.rollback(txn_id).await.ok();
            return Err(e);
        }

        let mut modality_status = existing.modality_status.clone();

        // Macro-like closure for recording undo + handling error with rollback.
        // For updates, record the MVCC version so commit can detect conflicts.
        let current_version = existing.version;

        // Update each modality with transactional protection
        let mut graph_node = None;
        if let Some(ref graph_input) = input.graph {
            match self.process_graph(id, graph_input).await {
                Ok(node) => {
                    graph_node = Some(node);
                    modality_status.graph = true;
                    self.txn_manager
                        .record_undo(txn_id, &entity_id_str, "graph", None, current_version)
                        .await
                        .ok();
                }
                Err(e) => {
                    self.txn_manager.rollback(txn_id).await.ok();
                    return Err(e);
                }
            }
        }

        let mut embedding = None;
        if let Some(ref vector_input) = input.vector {
            match self.process_vector(id, vector_input).await {
                Ok(emb) => {
                    embedding = Some(emb);
                    modality_status.vector = true;
                    self.txn_manager
                        .record_undo(txn_id, &entity_id_str, "vector", None, current_version)
                        .await
                        .ok();
                }
                Err(e) => {
                    self.txn_manager.rollback(txn_id).await.ok();
                    return Err(e);
                }
            }
        }

        let mut document = None;
        if let Some(ref doc_input) = input.document {
            match self.process_document(id, doc_input).await {
                Ok(doc) => {
                    document = Some(doc);
                    modality_status.document = true;
                    self.txn_manager
                        .record_undo(txn_id, &entity_id_str, "document", None, current_version)
                        .await
                        .ok();
                }
                Err(e) => {
                    self.txn_manager.rollback(txn_id).await.ok();
                    return Err(e);
                }
            }
        }

        let mut tensor = None;
        if let Some(ref tensor_input) = input.tensor {
            match self.process_tensor(id, tensor_input).await {
                Ok(t) => {
                    tensor = Some(t);
                    modality_status.tensor = true;
                    self.txn_manager
                        .record_undo(txn_id, &entity_id_str, "tensor", None, current_version)
                        .await
                        .ok();
                }
                Err(e) => {
                    self.txn_manager.rollback(txn_id).await.ok();
                    return Err(e);
                }
            }
        }

        let mut semantic = None;
        if let Some(ref sem_input) = input.semantic {
            match self.process_semantic(id, sem_input).await {
                Ok(ann) => {
                    semantic = Some(ann);
                    modality_status.semantic = true;
                    self.txn_manager
                        .record_undo(txn_id, &entity_id_str, "semantic", None, current_version)
                        .await
                        .ok();
                }
                Err(e) => {
                    self.txn_manager.rollback(txn_id).await.ok();
                    return Err(e);
                }
            }
        }

        // Update provenance
        let mut provenance_chain_length = 0;
        if let Some(ref prov_input) = input.provenance {
            match self.process_provenance(id, prov_input).await {
                Ok(chain_len) => {
                    provenance_chain_length = chain_len;
                    modality_status.provenance = true;
                    self.txn_manager
                        .record_undo(txn_id, &entity_id_str, "provenance", None, current_version)
                        .await
                        .ok();
                }
                Err(e) => {
                    self.txn_manager.rollback(txn_id).await.ok();
                    return Err(e);
                }
            }
        }

        // Update spatial
        let mut spatial_data = None;
        if let Some(ref spatial_input) = input.spatial {
            match self.process_spatial(id, spatial_input).await {
                Ok(data) => {
                    spatial_data = Some(data);
                    modality_status.spatial = true;
                    self.txn_manager
                        .record_undo(txn_id, &entity_id_str, "spatial", None, current_version)
                        .await
                        .ok();
                }
                Err(e) => {
                    self.txn_manager.rollback(txn_id).await.ok();
                    return Err(e);
                }
            }
        }

        // Create new version snapshot
        let snapshot = self.create_snapshot(id, &input, &modality_status);
        let version = match self
            .temporal
            .append(id.as_str(), snapshot, "system", Some("Update"))
            .await
        {
            Ok(v) => v,
            Err(e) => {
                self.txn_manager.rollback(txn_id).await.ok();
                return Err(OctadError::ModalityError {
                    modality: "temporal".to_string(),
                    message: e.to_string(),
                });
            }
        };

        // All modality writes succeeded — commit the transaction
        if let Err(e) = self.txn_manager.commit(txn_id).await {
            return Err(OctadError::ConsistencyViolation(format!(
                "Transaction commit failed: {e}"
            )));
        }

        // Update status
        let status = OctadStatus {
            id: id.clone(),
            created_at: existing.created_at,
            modified_at: now,
            version,
            modality_status: modality_status.clone(),
        };

        self.wal_commit(&entity_id_str).await?;

        // Update registry
        self.octads
            .write()
            .await
            .insert(id.as_str().to_string(), status.clone());

        info!(id = %id, version = version, "Updated octad (transaction committed)");

        Ok(Octad {
            id: id.clone(),
            status,
            graph_node,
            embedding,
            tensor,
            semantic,
            document,
            version_count: version,
            provenance_chain_length,
            spatial_data,
        })
    }

    async fn get(&self, id: &OctadId) -> Result<Option<Octad>, OctadError> {
        self.load_octad(id).await
    }

    #[instrument(skip(self))]
    async fn delete(&self, id: &OctadId) -> Result<(), OctadError> {
        let _writing = self.lock_entity(id).await;
        let entity_id_str = id.as_str().to_string();

        // Check existence before beginning transaction
        let existing = {
            let octads = self.octads.read().await;
            octads.get(id.as_str()).cloned()
        };

        let existing = existing.ok_or_else(|| OctadError::NotFound(id.to_string()))?;

        // Begin ACID transaction for atomic delete across all modalities
        let txn_id = self.txn_manager.begin(IsolationLevel::ReadCommitted).await;

        // Acquire exclusive locks on all populated modalities
        let populated: Vec<&str> = [
            existing.modality_status.graph.then_some("graph"),
            existing.modality_status.vector.then_some("vector"),
            existing.modality_status.document.then_some("document"),
            existing.modality_status.tensor.then_some("tensor"),
            existing.modality_status.semantic.then_some("semantic"),
            existing.modality_status.provenance.then_some("provenance"),
            existing.modality_status.spatial.then_some("spatial"),
            Some("temporal"), // Always exists
        ]
        .into_iter()
        .flatten()
        .collect();

        for modality in &populated {
            if let Err(e) = self
                .txn_manager
                .acquire_lock(txn_id, &entity_id_str, modality, LockType::Exclusive)
                .await
            {
                self.txn_manager.rollback(txn_id).await.ok();
                return Err(OctadError::ConsistencyViolation(format!(
                    "Failed to acquire lock on {modality} for delete: {e}"
                )));
            }
        }

        // Write PENDING intent to WAL before any modality writes, once nothing but
        // a storage failure can stop them.
        if let Err(e) = self
            .wal_append(WalOperation::Delete, WalModality::All, &entity_id_str, b"")
            .await
        {
            self.txn_manager.rollback(txn_id).await.ok();
            return Err(e);
        }

        // Record undo entries for populated modalities so the transaction
        // manager tracks the scope of this delete for version bookkeeping.
        for modality in &populated {
            self.txn_manager
                .record_undo(txn_id, &entity_id_str, modality, None, existing.version)
                .await
                .ok();
        }

        // Delete from each modality store
        // Note: We don't delete from temporal to preserve history
        let failed = |modality: &str, message: String| OctadError::ModalityError {
            modality: modality.to_string(),
            message: format!("delete failed: {message}"),
        };
        let deleted = async {
            self.vector
                .delete(id.as_str())
                .await
                .map_err(|e| failed("vector", e.to_string()))?;
            self.document
                .delete(id.as_str())
                .await
                .map_err(|e| failed("document", e.to_string()))?;
            // Without this the text stays searchable, and returns on restart.
            self.document
                .commit()
                .await
                .map_err(|e| failed("document", e.to_string()))?;
            self.tensor
                .delete(id.as_str())
                .await
                .map_err(|e| failed("tensor", e.to_string()))?;
            Ok(())
        }
        .await;
        if let Err(e) = deleted {
            self.txn_manager.rollback(txn_id).await.ok();
            return Err(e);
        }
        // Graph and semantic don't have simple delete-by-id

        // Commit the transaction
        if let Err(e) = self.txn_manager.commit(txn_id).await {
            return Err(OctadError::ConsistencyViolation(format!(
                "Transaction commit failed during delete: {e}"
            )));
        }

        self.wal_commit(&entity_id_str).await?;

        // Remove from registry only after successful commit
        self.octads.write().await.remove(id.as_str());

        info!(id = %id, "Deleted octad (transaction committed)");
        Ok(())
    }

    async fn status(&self, id: &OctadId) -> Result<Option<OctadStatus>, OctadError> {
        Ok(self.octads.read().await.get(id.as_str()).cloned())
    }

    async fn search_similar(&self, embedding: &[f32], k: usize) -> Result<Vec<Octad>, OctadError> {
        Ok(self
            .search_similar_scored(embedding, k)
            .await?
            .into_iter()
            .map(|(octad, _score)| octad)
            .collect())
    }

    async fn search_similar_scored(
        &self,
        embedding: &[f32],
        k: usize,
    ) -> Result<Vec<(Octad, f32)>, OctadError> {
        let results =
            self.vector
                .search(embedding, k)
                .await
                .map_err(|e| OctadError::ModalityError {
                    modality: "vector".to_string(),
                    message: e.to_string(),
                })?;

        // Preserve the vector store's relevance order and carry each score
        // through to the caller (the API surfaces it; no fabricated ranking).
        let mut octads = Vec::new();
        for result in results {
            if let Some(octad) = self.load_octad(&OctadId::new(&result.id)).await? {
                octads.push((octad, result.score));
            }
        }

        Ok(octads)
    }

    async fn search_text(&self, query: &str, limit: usize) -> Result<Vec<Octad>, OctadError> {
        Ok(self
            .search_text_scored(query, limit)
            .await?
            .into_iter()
            .map(|(octad, _score)| octad)
            .collect())
    }

    async fn search_text_scored(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<(Octad, f32)>, OctadError> {
        let results =
            self.document
                .search(query, limit)
                .await
                .map_err(|e| OctadError::ModalityError {
                    modality: "document".to_string(),
                    message: e.to_string(),
                })?;

        let mut octads = Vec::new();
        for result in results {
            if let Some(octad) = self.load_octad(&OctadId::new(&result.id)).await? {
                octads.push((octad, result.score));
            }
        }

        Ok(octads)
    }

    async fn query_related(&self, id: &OctadId, predicate: &str) -> Result<Vec<Octad>, OctadError> {
        let node = GraphNode::new(id.to_iri(&self.config.base_iri));
        let edges = self
            .graph
            .outgoing(&node)
            .await
            .map_err(|e| OctadError::ModalityError {
                modality: "graph".to_string(),
                message: e.to_string(),
            })?;

        let predicate_iri = format!("{}/{}", self.config.base_iri, predicate);
        let mut octads = Vec::new();

        for edge in edges {
            if edge.predicate.iri == predicate_iri {
                if let GraphObject::Node(target) = edge.object {
                    // Extract ID from IRI
                    let target_id = target
                        .iri
                        .strip_prefix(&format!("{}/", self.config.base_iri))
                        .unwrap_or(&target.iri);

                    if let Some(octad) = self.load_octad(&OctadId::new(target_id)).await? {
                        octads.push(octad);
                    }
                }
            }
        }

        Ok(octads)
    }

    async fn list(&self, limit: usize, offset: usize) -> Result<Vec<Octad>, OctadError> {
        let octads = self.octads.read().await;
        let ids: Vec<String> = octads.keys().skip(offset).take(limit).cloned().collect();
        drop(octads);

        let mut result = Vec::with_capacity(ids.len());
        for id_str in ids {
            if let Some(octad) = self.load_octad(&OctadId::new(&id_str)).await? {
                result.push(octad);
            }
        }
        Ok(result)
    }

    async fn at_time(&self, id: &OctadId, time: Timestamp) -> Result<Option<Octad>, OctadError> {
        let version = self
            .temporal
            .at_time(id.as_str(), time)
            .await
            .map_err(|e| OctadError::ModalityError {
                modality: "temporal".to_string(),
                message: e.to_string(),
            })?;

        let Some(v) = version else {
            return Ok(None);
        };

        let snap = &v.data;
        let ms = &snap.modality_status;

        // Graph node is a pure function of the entity IRI — no store lookup needed.
        let graph_node = ms
            .graph
            .then(|| GraphNode::new(id.to_iri(&self.config.base_iri)));

        // Reconstruct each modality from the snapshot input captured at write time.
        // If a modality was active but its input is absent (written in an earlier
        // update not captured here), the field is None — honest partial data.
        let embedding = if ms.vector {
            snap.input.vector.as_ref().map(|vi| Embedding {
                id: id.as_str().to_string(),
                vector: vi.embedding.clone(),
                metadata: HashMap::new(),
            })
        } else {
            None
        };

        let document = if ms.document {
            snap.input.document.as_ref().map(|di| Document {
                id: id.as_str().to_string(),
                title: di.title.clone(),
                body: di.body.clone(),
                fields: di.fields.clone(),
                metadata: HashMap::new(),
            })
        } else {
            None
        };

        let tensor = if ms.tensor {
            snap.input.tensor.as_ref().map(|ti| Tensor {
                id: id.as_str().to_string(),
                shape: ti.shape.clone(),
                dtype: DType::Float64,
                data: ti.data.clone(),
                metadata: HashMap::new(),
            })
        } else {
            None
        };

        let semantic = if ms.semantic {
            snap.input.semantic.as_ref().map(|si| {
                let mut properties = HashMap::new();
                for (k, val) in &si.properties {
                    properties.insert(
                        k.clone(),
                        SemanticValue::TypedLiteral {
                            value: val.clone(),
                            datatype: "https://www.w3.org/2001/XMLSchema#string".to_string(),
                        },
                    );
                }
                SemanticAnnotation {
                    entity_id: id.as_str().to_string(),
                    types: si.types.clone(),
                    properties,
                    provenance: Provenance::default(),
                }
            })
        } else {
            None
        };

        let spatial_data = if ms.spatial {
            snap.input.spatial.as_ref().map(|si| {
                let geometry_type = si
                    .geometry_type
                    .as_deref()
                    .map(|s| match s {
                        "LineString" => GeometryType::LineString,
                        "Polygon" => GeometryType::Polygon,
                        "MultiPoint" => GeometryType::MultiPoint,
                        "MultiPolygon" => GeometryType::MultiPolygon,
                        _ => GeometryType::Point,
                    })
                    .unwrap_or(GeometryType::Point);
                SpatialData {
                    coordinates: Coordinates::new_unchecked(si.latitude, si.longitude, si.altitude),
                    geometry_type,
                    srid: si.srid.unwrap_or(4326),
                    properties: si.properties.clone(),
                }
            })
        } else {
            None
        };

        let status = OctadStatus {
            id: id.clone(),
            created_at: snap.timestamp,
            modified_at: snap.timestamp,
            version: v.version,
            modality_status: snap.modality_status.clone(),
        };

        Ok(Some(Octad {
            id: id.clone(),
            status,
            graph_node,
            embedding,
            tensor,
            semantic,
            document,
            version_count: v.version,
            provenance_chain_length: 0,
            spatial_data,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OctadBuilder;
    use verisim_document::TantivyDocumentStore;
    use verisim_graph::SimpleGraphStore;
    use verisim_provenance::InMemoryProvenanceStore;
    use verisim_semantic::InMemorySemanticStore;
    use verisim_spatial::InMemorySpatialStore;
    use verisim_temporal::InMemoryVersionStore;
    use verisim_tensor::InMemoryTensorStore;
    use verisim_vector::{BruteForceVectorStore, DistanceMetric};

    fn create_test_store() -> InMemoryOctadStore<
        SimpleGraphStore,
        BruteForceVectorStore,
        TantivyDocumentStore,
        InMemoryTensorStore,
        InMemorySemanticStore,
        InMemoryVersionStore<OctadSnapshot>,
        InMemoryProvenanceStore,
        InMemorySpatialStore,
    > {
        let config = OctadConfig {
            vector_dimension: 3,
            ..Default::default()
        };

        InMemoryOctadStore::new(
            config,
            Arc::new(SimpleGraphStore::in_memory().unwrap()),
            Arc::new(BruteForceVectorStore::new(3, DistanceMetric::Cosine)),
            Arc::new(TantivyDocumentStore::in_memory().unwrap()),
            Arc::new(InMemoryTensorStore::new()),
            Arc::new(InMemorySemanticStore::new()),
            Arc::new(InMemoryVersionStore::new()),
            Arc::new(InMemoryProvenanceStore::new()),
            Arc::new(InMemorySpatialStore::new()),
        )
    }

    #[tokio::test]
    async fn test_create_and_get_octad() {
        let store = create_test_store();

        let input = OctadBuilder::new()
            .with_document("Test Document", "This is a test body")
            .with_embedding(vec![0.1, 0.2, 0.3])
            .build();

        let octad = store.create(input).await.unwrap();
        assert!(octad.status.modality_status.document);
        assert!(octad.status.modality_status.vector);
        assert!(octad.status.modality_status.temporal);

        let retrieved = store.get(&octad.id).await.unwrap();
        assert!(retrieved.is_some());
        let retrieved = retrieved.unwrap();
        assert_eq!(retrieved.id, octad.id);
    }

    #[tokio::test]
    async fn test_vector_search() {
        let store = create_test_store();

        let input1 = OctadBuilder::new()
            .with_document("First", "First document")
            .with_embedding(vec![1.0, 0.0, 0.0])
            .build();

        let input2 = OctadBuilder::new()
            .with_document("Second", "Second document")
            .with_embedding(vec![0.9, 0.1, 0.0])
            .build();

        let input3 = OctadBuilder::new()
            .with_document("Third", "Third document")
            .with_embedding(vec![0.0, 1.0, 0.0])
            .build();

        store.create(input1).await.unwrap();
        store.create(input2).await.unwrap();
        store.create(input3).await.unwrap();

        let results = store.search_similar(&[1.0, 0.0, 0.0], 2).await.unwrap();
        assert_eq!(results.len(), 2);
    }

    #[tokio::test]
    async fn test_document_search() {
        let store = create_test_store();

        let input1 = OctadBuilder::new()
            .with_document("Rust Programming", "Rust is a systems programming language")
            .with_embedding(vec![0.1, 0.2, 0.3])
            .build();

        let input2 = OctadBuilder::new()
            .with_document("Python Tutorial", "Python is great for beginners")
            .with_embedding(vec![0.4, 0.5, 0.6])
            .build();

        store.create(input1).await.unwrap();
        store.create(input2).await.unwrap();

        let results = store.search_text("Rust", 10).await.unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].document.as_ref().unwrap().title.contains("Rust"));
    }

    #[tokio::test]
    async fn test_update_octad() {
        let store = create_test_store();

        let input = OctadBuilder::new()
            .with_document("Original", "Original content")
            .with_embedding(vec![0.1, 0.2, 0.3])
            .build();

        let octad = store.create(input).await.unwrap();
        assert_eq!(octad.status.version, 1);

        let update_input = OctadBuilder::new()
            .with_document("Updated", "Updated content")
            .build();

        let updated = store.update(&octad.id, update_input).await.unwrap();
        assert_eq!(updated.status.version, 2);
        assert!(updated.document.as_ref().unwrap().title.contains("Updated"));
    }

    #[tokio::test]
    async fn test_at_time_returns_historical_not_current() {
        // A1 regression: at_time must reconstruct from the snapshot, not return
        // current state with patched version info.
        let store = create_test_store();

        let input_v1 = OctadBuilder::new()
            .with_document("Version One", "Body at version 1")
            .with_embedding(vec![0.1, 0.2, 0.3])
            .build();

        let octad = store.create(input_v1).await.unwrap();
        let after_v1 = Timestamp::now();

        // Brief pause so the v2 snapshot timestamp is strictly after after_v1.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;

        let input_v2 = OctadBuilder::new()
            .with_document("Version Two", "Body at version 2")
            .build();
        let _updated = store.update(&octad.id, input_v2).await.unwrap();

        // Querying at after_v1 must return v1 data, NOT the current v2 title.
        let historical = store.at_time(&octad.id, after_v1).await.unwrap();
        assert!(historical.is_some(), "expected a historical snapshot");
        let h = historical.unwrap();
        assert_eq!(h.status.version, 1);
        let title = h.document.as_ref().map(|d| d.title.as_str()).unwrap_or("");
        assert_eq!(
            title, "Version One",
            "at_time returned current state instead of historical snapshot"
        );
    }

    #[tokio::test]
    async fn create_with_id_honours_the_key_and_refuses_it_once_used() {
        let store = create_test_store();
        let key = OctadId::new("chosen-key");
        let input = OctadBuilder::new().with_document("T", "B").build();

        let octad = store
            .create_with_id(key.clone(), input.clone())
            .await
            .unwrap();
        assert_eq!(octad.id, key);
        assert!(matches!(
            store.create_with_id(key.clone(), input.clone()).await,
            Err(OctadError::AlreadyExists(_))
        ));

        // A deleted octad's key stays used: its history is kept.
        store.delete(&key).await.unwrap();
        assert!(matches!(
            store.create_with_id(key, input).await,
            Err(OctadError::AlreadyExists(_))
        ));
    }

    #[tokio::test]
    async fn metadata_accumulates_across_writes_and_relationships_read_back() {
        let store = create_test_store();
        let mut first = OctadBuilder::new()
            .with_document("T", "B")
            .with_relationships(vec![("depends_on", "b"), ("cites", "a")])
            .build();
        first.metadata.insert("k".to_string(), "1".to_string());
        first.metadata.insert("kept".to_string(), "yes".to_string());
        let octad = store.create(first).await.unwrap();

        let mut second = OctadInput::default();
        second.metadata.insert("k".to_string(), "2".to_string());
        store.update(&octad.id, second).await.unwrap();

        let metadata = store.metadata(&octad.id).await.unwrap();
        assert_eq!(metadata.get("k").map(String::as_str), Some("2"));
        assert_eq!(metadata.get("kept").map(String::as_str), Some("yes"));

        let rels = store.relationships(&octad.id).await.unwrap();
        assert_eq!(
            rels,
            vec![
                ("cites".to_string(), "a".to_string()),
                ("depends_on".to_string(), "b".to_string())
            ]
        );
    }
}
