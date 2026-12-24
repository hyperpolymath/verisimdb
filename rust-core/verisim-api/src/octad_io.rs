// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>

//! The HTTP edge of the octad wire schema: how a [`schema::OctadWrite`]
//! becomes an [`OctadInput`], and how a stored octad is read back as a
//! [`schema::OctadRead`].
//!
//! The schema is defined in `src/abi/VeriSimDB/ABI/OctadSchema.idr`; see
//! `docs/octad-schema.adoc`.

use std::collections::{BTreeMap, HashMap};

use axum::body::Bytes;
use axum::extract::{FromRequest, Request};
use axum::http::header::CONTENT_TYPE;
use verisim_octad::{
    Octad, OctadDocumentInput, OctadGraphInput, OctadId, OctadInput, OctadProvenanceInput,
    OctadSemanticInput, OctadSpatialInput, OctadTensorInput, OctadVectorInput, SemanticValue,
};

use crate::schema::{
    self, DocumentRead, OctadKey, OctadRead, OctadWrite, RepoRef, SemanticRead, SpatialRead,
    StatusRead, StringMap, TensorContent, UserMetadata, RESERVED_METADATA_PREFIX,
};
use crate::{ApiError, ConcreteOctadStore};

/// The metadata key under which the server keeps an octad's `repo`, as the
/// JSON of a [`RepoRef`].  One key, so a later write replaces it whole.
pub const REPO_METADATA_KEY: &str = "verisim:repo";

/// The geometry types the spatial modality stores.  Any other name is
/// refused rather than silently stored as a point.
const GEOMETRY_TYPES: [&str; 5] = [
    "Point",
    "LineString",
    "Polygon",
    "MultiPoint",
    "MultiPolygon",
];

/// A request body judged by the octad schema ([`schema::decode_write`]),
/// not by serde's defaults: objects only, no repeated key, the exact
/// `chora` forms.
///
/// A body that is not `application/json` is refused with 415; one of the
/// wrong shape, with 422; one that breaks a cross-field rule (`body`
/// without `title`), with 400.  Each answer carries the schema's reason.
pub struct OctadWriteBody(pub OctadWrite);

impl<S: Send + Sync> FromRequest<S> for OctadWriteBody {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let is_json = req
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| {
                let mime = v.split(';').next().unwrap_or("").trim();
                mime.eq_ignore_ascii_case("application/json")
            })
            .unwrap_or(false);
        if !is_json {
            return Err(ApiError::UnsupportedMediaType(
                "expected request with `Content-Type: application/json`".to_string(),
            ));
        }
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string()))?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| ApiError::BadRequest("request body is not UTF-8".to_string()))?;
        // Malformed JSON is a bad request (400), as axum's own extractor
        // answers it; well-formed JSON of the wrong shape is 422.
        serde_json::from_str::<serde::de::IgnoredAny>(text)
            .map_err(|e| ApiError::BadRequest(format!("malformed JSON: {e}")))?;
        let write = schema::parse_write(text).map_err(ApiError::Unprocessable)?;
        write
            .validate()
            .map_err(|e| ApiError::BadRequest(e.to_string()))?;
        Ok(OctadWriteBody(write))
    }
}

/// Turn a judged write into the store's input.
///
/// `existing_semantic` is the octad's current semantic content, for an
/// update: types and properties are one modality, so a write that supplies
/// only one of them keeps the other.
pub fn write_to_input(
    write: &OctadWrite,
    existing_semantic: Option<&SemanticRead>,
) -> Result<OctadInput, ApiError> {
    let mut input = OctadInput::default();

    if let Some(title) = &write.title {
        input.document = Some(OctadDocumentInput {
            title: title.clone(),
            body: write.body.clone().unwrap_or_default(),
            fields: HashMap::new(),
        });
    }

    if let Some(embedding) = &write.embedding {
        input.vector = Some(OctadVectorInput {
            embedding: embedding.clone(),
            model: None,
        });
    }

    if write.types.is_some() || write.properties.is_some() {
        let types = match (&write.types, existing_semantic) {
            (Some(t), _) => t.clone(),
            (None, Some(old)) => old.types.clone(),
            (None, None) => Vec::new(),
        };
        let properties = match (&write.properties, existing_semantic) {
            (Some(p), _) => p.0.clone(),
            (None, Some(old)) => old.properties.0.clone(),
            (None, None) => BTreeMap::new(),
        };
        input.semantic = Some(OctadSemanticInput {
            types,
            properties: properties.into_iter().collect(),
        });
    }

    if let Some(relationships) = &write.relationships {
        input.graph = Some(OctadGraphInput {
            relationships: relationships.clone(),
        });
    }

    if let Some(tensor) = &write.tensor {
        input.tensor = Some(OctadTensorInput {
            shape: tensor.shape.clone(),
            data: tensor.data.clone(),
        });
    }

    if let Some(p) = &write.provenance {
        input.provenance = Some(OctadProvenanceInput {
            event_type: p.event_type.clone(),
            actor: p.actor.clone(),
            source: p.source.clone(),
            description: p.description.clone(),
        });
    }

    if let Some(s) = &write.spatial {
        if let Some(g) = &s.geometry_type {
            if !GEOMETRY_TYPES.contains(&g.as_str()) {
                return Err(ApiError::BadRequest(format!(
                    "unknown geometry_type `{g}`: expected one of {}",
                    GEOMETRY_TYPES.join(", ")
                )));
            }
        }
        input.spatial = Some(OctadSpatialInput {
            latitude: s.latitude,
            longitude: s.longitude,
            altitude: s.altitude,
            geometry_type: s.geometry_type.clone(),
            srid: s.srid,
            properties: s
                .properties
                .as_ref()
                .map(|m| m.0.clone().into_iter().collect())
                .unwrap_or_default(),
        });
    }

    if let Some(metadata) = &write.metadata {
        input.metadata = metadata.entries().clone().into_iter().collect();
    }
    if let Some(repo) = &write.repo {
        let encoded = serde_json::to_string(repo)
            .map_err(|e| ApiError::Serialization(format!("repo: {e}")))?;
        input
            .metadata
            .insert(REPO_METADATA_KEY.to_string(), encoded);
    }

    Ok(input)
}

/// Read a stored octad back in the schema's read shape.
///
/// The result is checked against the schema ([`OctadRead::validate`])
/// before it is returned: a stored octad the schema cannot describe is a
/// server fault, reported as one, never sent.
pub async fn read_octad(store: &ConcreteOctadStore, octad: &Octad) -> Result<OctadRead, ApiError> {
    let internal = |what: &str, e: String| ApiError::Internal(format!("read-back {what}: {e}"));

    let relationships = if octad.graph_node.is_some() {
        Some(
            store
                .relationships(&octad.id)
                .await
                .map_err(|e| internal("graph", e.to_string()))?,
        )
    } else {
        None
    };

    let mut stored = store
        .metadata(&octad.id)
        .await
        .map_err(|e| internal("metadata", e.to_string()))?;
    let repo = match stored.remove(REPO_METADATA_KEY) {
        Some(text) => Some(
            serde_json::from_str::<RepoRef>(&text)
                .map_err(|e| internal("repo", format!("stored value is not a repo: {e}")))?,
        ),
        None => None,
    };
    if let Some(k) = stored
        .keys()
        .find(|k| k.starts_with(RESERVED_METADATA_PREFIX))
    {
        // Only a writer from before the schema could have stored this.
        return Err(internal(
            "metadata",
            format!("stored key `{k}` is in the reserved `verisim:` namespace"),
        ));
    }
    let metadata =
        UserMetadata::new(stored.into_iter().collect()).map_err(|e| internal("metadata", e))?;

    let read = OctadRead {
        id: OctadKey::try_from(octad.id.as_str().to_string()).map_err(|e| internal("id", e))?,
        status: StatusRead {
            created_at: octad.status.created_at.to_rfc3339(),
            modified_at: octad.status.modified_at.to_rfc3339(),
            version: octad.status.version,
        },
        has_graph: octad.graph_node.is_some(),
        has_vector: octad.embedding.is_some(),
        has_tensor: octad.tensor.is_some(),
        has_semantic: octad.semantic.is_some(),
        has_document: octad.document.is_some(),
        has_provenance: octad.provenance_chain_length > 0,
        has_spatial: octad.spatial_data.is_some(),
        version_count: octad.version_count,
        provenance_chain_length: octad.provenance_chain_length,
        repo,
        document: octad.document.as_ref().map(|d| DocumentRead {
            title: d.title.clone(),
            body: d.body.clone(),
        }),
        embedding: octad.embedding.as_ref().map(|e| e.vector.clone()),
        semantic: semantic_of(octad),
        relationships,
        tensor: octad.tensor.as_ref().map(|t| TensorContent {
            shape: t.shape.clone(),
            data: t.data.clone(),
        }),
        spatial: octad.spatial_data.as_ref().map(|s| SpatialRead {
            latitude: s.coordinates.latitude,
            longitude: s.coordinates.longitude,
            altitude: s.coordinates.altitude,
            geometry_type: s.geometry_type.to_string(),
            srid: s.srid,
            properties: StringMap(s.properties.clone().into_iter().collect()),
        }),
        metadata,
    };
    read.validate()
        .map_err(|e| internal("schema", e.to_string()))?;
    Ok(read)
}

/// The current semantic content of an octad, in the read shape (for an
/// update's merge of types and properties).
pub fn semantic_of(octad: &Octad) -> Option<SemanticRead> {
    octad.semantic.as_ref().map(|a| SemanticRead {
        types: a.types.clone(),
        properties: StringMap(
            a.properties
                .iter()
                .map(|(k, v)| (k.clone(), lexical(v)))
                .collect(),
        ),
    })
}

/// A semantic value by its lexical form.  Values written through the API
/// are typed string literals, which read back exactly.
fn lexical(v: &SemanticValue) -> String {
    match v {
        SemanticValue::TypedLiteral { value, .. } | SemanticValue::LangString { value, .. } => {
            value.clone()
        }
        SemanticValue::Reference(iri) => iri.clone(),
        SemanticValue::Collection(items) => items.iter().map(lexical).collect::<Vec<_>>().join(" "),
    }
}

/// The key a write chose, if any, as a store id.
pub fn chosen_id(write: &OctadWrite) -> Option<OctadId> {
    write.id.as_ref().map(|k| OctadId::new(k.as_str()))
}
