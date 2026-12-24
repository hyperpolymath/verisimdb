// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>

//! The octad wire schema, Rust side.
//!
//! The schema is defined once, in Idris2:
//! `src/abi/VeriSimDB/ABI/OctadSchema.idr`.  These serde types conform to
//! it.  The correspondence is checked, not asserted: every fixture in
//! `tests/fixtures/octad/` is judged by the Idris type checker
//! (`scripts/check-octad-schema.sh`) and by
//! `tests/octad_schema_fixtures.rs` here, and both must reach the verdict
//! the fixture manifest records.  A change to either side that is not made
//! to the other fails one of the two.
//!
//! Deliberate departures from plain `derive(Deserialize)`, each to agree
//! with the Idris decoder:
//!
//! * every object refuses unknown fields;
//! * a string map ([`StringMap`], [`UserMetadata`]) refuses a repeated key
//!   (serde's `HashMap` would keep the last one silently);
//! * [`ChoraRef`] accepts exactly `"unmapped"` or `{"mapped": {...}}`
//!   (serde's derived enum would also take `{"unmapped": null}`);
//! * validated strings ([`OctadKey`], [`ChoraUuid`], [`RepoLabel`],
//!   [`ChoraSource`]) are judged when their field is read, as Idris does.

use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
use std::fmt;

/// Metadata keys in this namespace belong to the server (it keeps `repo`
/// there).  A writer may not set them and a reader never sees them.
pub const RESERVED_METADATA_PREFIX: &str = "verisim:";

// ---------------------------------------------------------------------------
// Objects only
// ---------------------------------------------------------------------------

// serde's derived struct visitor also accepts a JSON array, read
// positionally (`["k", ...]` would fill `id` from its first element, and
// `[]` would be an empty write).  The Idris decoder accepts only objects.
// `MapOnly` is a deserializer adapter that turns serde's request for a
// struct into a request for a map, so the JSON reader refuses an array with
// "invalid type: sequence, expected struct ...".  Every struct-typed field
// goes through `Obj` for the same reason.

struct MapOnly<D>(D);

macro_rules! forward_plain {
    ($($m:ident),* $(,)?) => {
        $(fn $m<V: Visitor<'de>>(self, v: V) -> Result<V::Value, D::Error> {
            self.0.$m(v)
        })*
    };
}

impl<'de, D: Deserializer<'de>> Deserializer<'de> for MapOnly<D> {
    type Error = D::Error;

    forward_plain!(
        deserialize_any,
        deserialize_bool,
        deserialize_i8,
        deserialize_i16,
        deserialize_i32,
        deserialize_i64,
        deserialize_i128,
        deserialize_u8,
        deserialize_u16,
        deserialize_u32,
        deserialize_u64,
        deserialize_u128,
        deserialize_f32,
        deserialize_f64,
        deserialize_char,
        deserialize_str,
        deserialize_string,
        deserialize_bytes,
        deserialize_byte_buf,
        deserialize_option,
        deserialize_unit,
        deserialize_seq,
        deserialize_map,
        deserialize_identifier,
        deserialize_ignored_any,
    );

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        v: V,
    ) -> Result<V::Value, D::Error> {
        self.0.deserialize_unit_struct(name, v)
    }
    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        v: V,
    ) -> Result<V::Value, D::Error> {
        self.0.deserialize_newtype_struct(name, v)
    }
    fn deserialize_tuple<V: Visitor<'de>>(self, len: usize, v: V) -> Result<V::Value, D::Error> {
        self.0.deserialize_tuple(len, v)
    }
    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        len: usize,
        v: V,
    ) -> Result<V::Value, D::Error> {
        self.0.deserialize_tuple_struct(name, len, v)
    }
    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        v: V,
    ) -> Result<V::Value, D::Error> {
        self.0.deserialize_enum(name, variants, v)
    }
    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        v: V,
    ) -> Result<V::Value, D::Error> {
        self.0.deserialize_map(v)
    }
    fn is_human_readable(&self) -> bool {
        self.0.is_human_readable()
    }
}

/// A struct value that must be written as a JSON object.
struct Obj<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Obj<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        T::deserialize(MapOnly(d)).map(Obj)
    }
}

fn obj<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<T, D::Error> {
    Obj::<T>::deserialize(d).map(|o| o.0)
}

fn opt_obj<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    Option::<Obj<T>>::deserialize(d).map(|o| o.map(|x| x.0))
}

/// Parse a whole document as a JSON object of shape `T`.
fn from_json_object<'de, T: Deserialize<'de>>(json: &'de str) -> Result<T, serde_json::Error> {
    let mut de = serde_json::Deserializer::from_str(json);
    let v = obj::<_, T>(&mut de)?;
    de.end()?;
    Ok(v)
}

/// A cross-field rule broken after every field parsed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SchemaError {
    /// `body` without `title`.
    #[error("body requires title; omitting it would discard document content")]
    BodyWithoutTitle,
    /// A `has_*` flag disagrees with the content present.
    #[error("has_{0} disagrees with the {0} content present")]
    FlagMismatch(&'static str),
}

// ---------------------------------------------------------------------------
// Validated strings
// ---------------------------------------------------------------------------

/// An octad key: 1 to 128 characters of `[A-Za-z0-9_-]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct OctadKey(String);

impl OctadKey {
    /// The key text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// True when `s` is a valid octad key (the Idris `isOctadKey`).
pub fn is_octad_key(s: &str) -> bool {
    !s.is_empty()
        && s.chars().count() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl TryFrom<String> for OctadKey {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        if is_octad_key(&s) {
            Ok(Self(s))
        } else {
            Err(format!(
                "invalid octad key `{s}`: want 1-128 characters of [A-Za-z0-9_-]"
            ))
        }
    }
}

impl From<OctadKey> for String {
    fn from(k: OctadKey) -> String {
        k.0
    }
}

/// A chora `:repo-uuid` in canonical text: 8-4-4-4-12 lowercase hex.  The
/// version nibble is not judged: the id is opaque, minted once by the
/// registry and carried, never re-derived.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ChoraUuid(String);

impl ChoraUuid {
    /// The uuid text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// True when `s` is a canonical chora uuid (the Idris `isChoraUuid`).
pub fn is_chora_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, &c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_digit() || (b'a'..=b'f').contains(&c),
        })
}

impl TryFrom<String> for ChoraUuid {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        if is_chora_uuid(&s) {
            Ok(Self(s))
        } else {
            Err(format!(
                "invalid chora uuid `{s}`: want canonical 8-4-4-4-12 lowercase hex"
            ))
        }
    }
}

impl From<ChoraUuid> for String {
    fn from(u: ChoraUuid) -> String {
        u.0
    }
}

/// Where a chora uuid was read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum ChoraSource {
    /// A row of hyperpolymath/chora-registry (authoritative).
    ChoraRegistry,
    /// The repository's own `<repo>_chora.deed`, read only when the
    /// registry has no row.
    RepoDeed,
}

impl ChoraSource {
    /// The wire word.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChoraRegistry => "chora-registry",
            Self::RepoDeed => "repo-deed",
        }
    }
}

impl TryFrom<String> for ChoraSource {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        match s.as_str() {
            "chora-registry" => Ok(Self::ChoraRegistry),
            "repo-deed" => Ok(Self::RepoDeed),
            _ => Err(format!(
                "unknown chora uuid source `{s}`: want chora-registry or repo-deed"
            )),
        }
    }
}

impl From<ChoraSource> for String {
    fn from(s: ChoraSource) -> String {
        s.as_str().to_string()
    }
}

/// A repository name, kept for display.  Never an id; never empty.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RepoLabel(String);

impl RepoLabel {
    /// The label text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RepoLabel {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        if s.is_empty() {
            Err("repo label must not be empty".to_string())
        } else {
            Ok(Self(s))
        }
    }
}

impl From<RepoLabel> for String {
    fn from(l: RepoLabel) -> String {
        l.0
    }
}

// ---------------------------------------------------------------------------
// Repository identity
// ---------------------------------------------------------------------------

/// A repository's identity: a minted chora uuid with its source, or the
/// explicit statement that none could be resolved.  Exactly two cases; no
/// string stands in for an id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ChoraRef {
    /// A minted uuid, and where it was read from.
    Mapped {
        /// The chora `:repo-uuid`.
        uuid: ChoraUuid,
        /// Where it was read from.
        source: ChoraSource,
    },
    /// No uuid could be resolved.
    Unmapped,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MappedChora {
    uuid: ChoraUuid,
    source: ChoraSource,
}

const CHORA_SHAPE: &str =
    "chora must be \"unmapped\" or {\"mapped\": {\"uuid\": ..., \"source\": ...}}";

impl Serialize for ChoraRef {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Unmapped => s.serialize_str("unmapped"),
            Self::Mapped { uuid, source } => {
                let mut m = BTreeMap::new();
                m.insert(
                    "mapped",
                    MappedChora {
                        uuid: uuid.clone(),
                        source: *source,
                    },
                );
                m.serialize(s)
            }
        }
    }
}

impl<'de> Deserialize<'de> for ChoraRef {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = ChoraRef;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str(CHORA_SHAPE)
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<ChoraRef, E> {
                if v == "unmapped" {
                    Ok(ChoraRef::Unmapped)
                } else {
                    Err(E::custom(CHORA_SHAPE))
                }
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<ChoraRef, A::Error> {
                match map.next_key::<String>()? {
                    Some(k) if k == "mapped" => {
                        let m: MappedChora = map.next_value::<Obj<MappedChora>>()?.0;
                        if map.next_key::<de::IgnoredAny>()?.is_some() {
                            return Err(de::Error::custom(CHORA_SHAPE));
                        }
                        Ok(ChoraRef::Mapped {
                            uuid: m.uuid,
                            source: m.source,
                        })
                    }
                    _ => Err(de::Error::custom(CHORA_SHAPE)),
                }
            }
            fn visit_unit<E: de::Error>(self) -> Result<ChoraRef, E> {
                Err(E::custom(CHORA_SHAPE))
            }
        }
        d.deserialize_any(V)
    }
}

/// The repository an octad is about.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoRef {
    /// The repository name, for display.
    pub label: RepoLabel,
    /// Its identity, or the explicit "unmapped".
    pub chora: ChoraRef,
}

// ---------------------------------------------------------------------------
// String maps
// ---------------------------------------------------------------------------

/// Read a JSON object of strings, refusing a repeated key.
fn read_unique_map<'de, A: MapAccess<'de>>(
    mut map: A,
) -> Result<BTreeMap<String, String>, A::Error> {
    let mut out = BTreeMap::new();
    while let Some(k) = map.next_key::<String>()? {
        if out.contains_key(&k) {
            return Err(de::Error::custom(format!("duplicate key `{k}`")));
        }
        let v: String = map.next_value()?;
        out.insert(k, v);
    }
    Ok(out)
}

/// A JSON object of string values with no key given twice.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct StringMap(pub BTreeMap<String, String>);

impl<'de> Deserialize<'de> for StringMap {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = StringMap;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an object of string values")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<StringMap, A::Error> {
                read_unique_map(map).map(StringMap)
            }
        }
        d.deserialize_map(V)
    }
}

/// User metadata: a [`StringMap`] with no key under
/// [`RESERVED_METADATA_PREFIX`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct UserMetadata(BTreeMap<String, String>);

impl UserMetadata {
    /// Build from entries, refusing a reserved key.
    pub fn new(entries: BTreeMap<String, String>) -> Result<Self, String> {
        match entries
            .keys()
            .find(|k| k.starts_with(RESERVED_METADATA_PREFIX))
        {
            Some(k) => Err(format!(
                "reserved metadata key `{k}`: keys beginning `{RESERVED_METADATA_PREFIX}` are the server's"
            )),
            None => Ok(Self(entries)),
        }
    }

    /// The entries.
    pub fn entries(&self) -> &BTreeMap<String, String> {
        &self.0
    }

    /// The entries, owned.
    pub fn into_entries(self) -> BTreeMap<String, String> {
        self.0
    }
}

impl<'de> Deserialize<'de> for UserMetadata {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = UserMetadata;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an object of string values")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<UserMetadata, A::Error> {
                // All entries first, then the reserved-key rule: the order
                // the Idris decoder judges them in.
                let entries = read_unique_map(map)?;
                UserMetadata::new(entries).map_err(de::Error::custom)
            }
        }
        d.deserialize_map(V)
    }
}

// ---------------------------------------------------------------------------
// The write shape
// ---------------------------------------------------------------------------

/// Tensor content: shape and row-major data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TensorContent {
    /// The shape.
    pub shape: Vec<usize>,
    /// The data, row-major.
    pub data: Vec<f64>,
}

/// One provenance event, as written.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvenanceWrite {
    /// created, modified, imported, normalized, drift_repaired, deleted, merged.
    pub event_type: String,
    /// Who or what caused the event.
    pub actor: String,
    /// Optional source identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Human-readable description.
    pub description: String,
}

/// Spatial content, as written.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpatialWrite {
    /// Latitude (WGS84, -90 to 90).
    pub latitude: f64,
    /// Longitude (WGS84, -180 to 180).
    pub longitude: f64,
    /// Altitude in metres.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub altitude: Option<f64>,
    /// Geometry type (defaults to Point).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geometry_type: Option<String>,
    /// SRID (defaults to 4326).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub srid: Option<u32>,
    /// Spatial properties.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub properties: Option<StringMap>,
}

/// What a writer sends to `POST /api/v1/octads` or `PUT /api/v1/octads/{id}`.
///
/// Every field is optional.  The fields of the earlier `OctadRequest` keep
/// their names and meaning; `id`, `repo` and `properties` are new.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OctadWrite {
    /// The key the writer chooses (for example ECHIDNA's content-addressed
    /// proof identity).  Absent: the server mints one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<OctadKey>,
    /// The repository this octad is about, when it is about one.
    #[serde(
        default,
        deserialize_with = "opt_obj",
        skip_serializing_if = "Option::is_none"
    )]
    pub repo: Option<RepoRef>,
    /// Document title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Document body (requires `title`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// Vector embedding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding: Option<Vec<f32>>,
    /// Semantic types.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub types: Option<Vec<String>>,
    /// Semantic properties.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub properties: Option<StringMap>,
    /// Graph relationships, (predicate, target id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relationships: Option<Vec<(String, String)>>,
    /// Tensor content.
    #[serde(
        default,
        deserialize_with = "opt_obj",
        skip_serializing_if = "Option::is_none"
    )]
    pub tensor: Option<TensorContent>,
    /// One provenance event.
    #[serde(
        default,
        deserialize_with = "opt_obj",
        skip_serializing_if = "Option::is_none"
    )]
    pub provenance: Option<ProvenanceWrite>,
    /// Spatial content.
    #[serde(
        default,
        deserialize_with = "opt_obj",
        skip_serializing_if = "Option::is_none"
    )]
    pub spatial: Option<SpatialWrite>,
    /// User metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<UserMetadata>,
}

impl OctadWrite {
    /// The cross-field rules, judged after every field parsed.
    pub fn validate(&self) -> Result<(), SchemaError> {
        if self.body.is_some() && self.title.is_none() {
            return Err(SchemaError::BodyWithoutTitle);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// The read shape
// ---------------------------------------------------------------------------

/// Version status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusRead {
    /// RFC 3339 creation time.
    pub created_at: String,
    /// RFC 3339 last-modified time.
    pub modified_at: String,
    /// Current version.
    pub version: u64,
}

/// Stored document content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocumentRead {
    /// Title.
    pub title: String,
    /// Body.
    pub body: String,
}

/// Stored semantic content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SemanticRead {
    /// Type IRIs.
    pub types: Vec<String>,
    /// Properties, by their lexical value.
    pub properties: StringMap,
}

/// Stored spatial content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpatialRead {
    /// Latitude.
    pub latitude: f64,
    /// Longitude.
    pub longitude: f64,
    /// Altitude in metres.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub altitude: Option<f64>,
    /// Geometry type.
    pub geometry_type: String,
    /// SRID.
    pub srid: u32,
    /// Spatial properties.
    pub properties: StringMap,
}

/// What `GET /api/v1/octads/{id}` returns: the summary the list endpoint
/// returns, then the stored content of each modality.  Each `has_*` flag is
/// true exactly when that modality's content is present (provenance: when
/// the chain is non-empty); [`OctadRead::validate`] checks it, as the Idris
/// record's erased proof does.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OctadRead {
    /// The octad key.
    pub id: OctadKey,
    /// Version status.
    #[serde(deserialize_with = "obj")]
    pub status: StatusRead,
    /// Graph content present.
    pub has_graph: bool,
    /// Vector content present.
    pub has_vector: bool,
    /// Tensor content present.
    pub has_tensor: bool,
    /// Semantic content present.
    pub has_semantic: bool,
    /// Document content present.
    pub has_document: bool,
    /// Provenance chain non-empty.
    pub has_provenance: bool,
    /// Spatial content present.
    pub has_spatial: bool,
    /// Number of temporal versions.
    pub version_count: u64,
    /// Number of provenance events.
    pub provenance_chain_length: u64,
    /// The repository this octad is about, when it is about one.
    #[serde(
        default,
        deserialize_with = "opt_obj",
        skip_serializing_if = "Option::is_none"
    )]
    pub repo: Option<RepoRef>,
    /// Document content.
    #[serde(
        default,
        deserialize_with = "opt_obj",
        skip_serializing_if = "Option::is_none"
    )]
    pub document: Option<DocumentRead>,
    /// Vector content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding: Option<Vec<f32>>,
    /// Semantic content.
    #[serde(
        default,
        deserialize_with = "opt_obj",
        skip_serializing_if = "Option::is_none"
    )]
    pub semantic: Option<SemanticRead>,
    /// Graph content: outgoing (predicate, target).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relationships: Option<Vec<(String, String)>>,
    /// Tensor content.
    #[serde(
        default,
        deserialize_with = "opt_obj",
        skip_serializing_if = "Option::is_none"
    )]
    pub tensor: Option<TensorContent>,
    /// Spatial content.
    #[serde(
        default,
        deserialize_with = "opt_obj",
        skip_serializing_if = "Option::is_none"
    )]
    pub spatial: Option<SpatialRead>,
    /// User metadata (always present, possibly empty).
    pub metadata: UserMetadata,
}

impl OctadRead {
    /// The flags agree with the content, judged in declaration order.
    pub fn validate(&self) -> Result<(), SchemaError> {
        let checks: [(&'static str, bool, bool); 7] = [
            ("graph", self.has_graph, self.relationships.is_some()),
            ("vector", self.has_vector, self.embedding.is_some()),
            ("tensor", self.has_tensor, self.tensor.is_some()),
            ("semantic", self.has_semantic, self.semantic.is_some()),
            ("document", self.has_document, self.document.is_some()),
            (
                "provenance",
                self.has_provenance,
                self.provenance_chain_length > 0,
            ),
            ("spatial", self.has_spatial, self.spatial.is_some()),
        ];
        for (name, flag, present) in checks {
            if flag != present {
                return Err(SchemaError::FlagMismatch(name));
            }
        }
        Ok(())
    }
}

/// Parse a write payload's shape, without the cross-field rules
/// ([`OctadWrite::validate`]).  The HTTP edge answers the two differently:
/// 422 for a body of the wrong shape, 400 for a broken rule.
pub fn parse_write(json: &str) -> Result<OctadWrite, String> {
    from_json_object(json).map_err(|e| e.to_string())
}

/// Parse and validate a write payload: the whole of the schema's judgement.
pub fn decode_write(json: &str) -> Result<OctadWrite, String> {
    let w = parse_write(json)?;
    w.validate().map_err(|e| e.to_string())?;
    Ok(w)
}

/// Parse and validate a read payload: the whole of the schema's judgement.
pub fn decode_read(json: &str) -> Result<OctadRead, String> {
    let r: OctadRead = from_json_object(json).map_err(|e| e.to_string())?;
    r.validate().map_err(|e| e.to_string())?;
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chora_uuid_shape_matches_the_idris_rule() {
        assert!(is_chora_uuid("7c88fa4f-896d-8d24-8389-196be4697013"));
        assert!(!is_chora_uuid(""));
        assert!(!is_chora_uuid("7C88FA4F-896D-8D24-8389-196BE4697013"));
        assert!(!is_chora_uuid("7c88fa4f896d8d248389196be4697013"));
        assert!(!is_chora_uuid("{7c88fa4f-896d-8d24-8389-196be4697013}"));
    }

    #[test]
    fn octad_key_is_ascii_only() {
        assert!(is_octad_key("abc-DEF_09"));
        assert!(!is_octad_key("é"));
        assert!(!is_octad_key(&"a".repeat(129)));
        assert!(is_octad_key(&"a".repeat(128)));
    }

    #[test]
    fn unmapped_never_takes_the_null_variant_form() {
        let r: Result<RepoRef, _> =
            serde_json::from_str(r#"{"label":"x","chora":{"unmapped":null}}"#);
        assert!(r.is_err());
    }
}
