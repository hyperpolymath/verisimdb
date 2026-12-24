-- SPDX-License-Identifier: MPL-2.0
-- SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>
--
-- The octad wire schema, defined once.
--
-- This module is the single definition of the JSON that a writer sends to
-- `POST /api/v1/octads` (and `PUT /api/v1/octads/{id}`), and of the JSON
-- that `GET /api/v1/octads/{id}` returns.  The Rust serde types in
-- `rust-core/verisim-api/src/schema.rs` conform to it.  The correspondence
-- is checked mechanically, not asserted: every fixture under
-- `tests/fixtures/octad/` is judged here, by the type checker evaluating
-- `decodeWrite` / `decodeRead`, and judged again by the Rust tests in
-- `rust-core/verisim-api/tests/octad_schema_fixtures.rs`.  Both must reach
-- the verdict the fixture manifest records (scripts/check-octad-schema.sh).
--
-- The decoders mirror serde's order of judgement, so that a refused
-- payload is refused for the same reason on both sides:
--   * keys are read in document order; an unknown key, or a key seen a
--     second time, is refused when it is reached, before its value;
--   * a value is judged when its key is reached (so a bad value earlier in
--     the object is reported before an unknown key later in it);
--   * a missing required field is reported after the whole object, the
--     first in declaration order;
--   * `null` for an optional field means absent (serde's `Option`);
--   * cross-field rules (body needs title; modality flags agree with the
--     content present) are judged last.
--
-- Identity (owner decision 2026-12-24): an octad that is about a repository
-- carries `repo`, whose `chora` is EITHER a minted chora `:repo-uuid` with
-- the source it was read from, OR the explicit word "unmapped".  There is no
-- empty-string id and no derived stand-in: the type has exactly those two
-- cases.  An octad that is not about a repository has no `repo` at all.

module VeriSimDB.ABI.OctadSchema

import Data.So

%default total

--------------------------------------------------------------------------------
-- JSON values
--------------------------------------------------------------------------------

||| A parsed JSON value.  Integers and fractions are kept apart because the
||| wire distinguishes them for integer fields (serde refuses `1.0` for a
||| `u64`).  Object members keep their order and their duplicates, so that a
||| duplicated key can be refused rather than silently collapsed.
public export
data JValue : Type where
  JNull : JValue
  JBool : Bool -> JValue
  JInt : Integer -> JValue
  JFrac : Double -> JValue
  JString : String -> JValue
  JArray : List JValue -> JValue
  JObject : List (String, JValue) -> JValue

--------------------------------------------------------------------------------
-- Why a payload is refused
--------------------------------------------------------------------------------

public export
data DecodeError : Type where
  ||| The value at this place must be a JSON object.
  ExpectedObject : (place : String) -> DecodeError
  ||| A key the shape does not define.
  UnknownField : String -> DecodeError
  ||| A field given twice in one object.
  DuplicateField : String -> DecodeError
  ||| A key given twice in one string map.
  DuplicateKey : String -> DecodeError
  ||| A required field is absent.
  MissingField : String -> DecodeError
  ||| The field's value has the wrong JSON type.
  WrongType : (field : String) -> DecodeError
  ||| An integer field outside its range.
  OutOfRange : (field : String) -> DecodeError
  ||| An octad key that is not 1-128 of [A-Za-z0-9_-].
  BadOctadKey : String -> DecodeError
  ||| A chora uuid not in canonical 8-4-4-4-12 lowercase hex form.
  BadChoraUuid : String -> DecodeError
  ||| `chora` is neither "unmapped" nor {"mapped": {...}}.
  BadChora : DecodeError
  ||| A uuid source other than "chora-registry" or "repo-deed".
  BadChoraSource : String -> DecodeError
  ||| A repository label must not be empty.
  EmptyRepoLabel : DecodeError
  ||| `body` without `title` would discard the document content.
  BodyWithoutTitle : DecodeError
  ||| Metadata keys beginning "verisim:" are the server's own.
  ReservedMetadataKey : String -> DecodeError
  ||| A `has_*` flag disagrees with the content present for that modality.
  FlagMismatch : (modality : String) -> DecodeError

||| Decide `So b`.  (Data.So.choose is not `public export`, so the type
||| checker could not evaluate a decoder built on it.)
public export
decideSo : (b : Bool) -> Either (So b) (So (not b))
decideSo True = Left Oh
decideSo False = Right Oh

||| True when decoding succeeded.
public export
accepted : Either e a -> Bool
accepted (Left _) = False
accepted (Right _) = True

--------------------------------------------------------------------------------
-- Validated atoms
--------------------------------------------------------------------------------

public export
isKeyChar : Char -> Bool
isKeyChar c =
  (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9')
  || c == '-' || c == '_'

||| An octad key: 1 to 128 characters of [A-Za-z0-9_-].
public export
isOctadKey : String -> Bool
isOctadKey s =
  let cs = unpack s in not (null cs) && length cs <= 128 && all isKeyChar cs

public export
record OctadKey where
  constructor MkOctadKey
  keyText : String
  0 keyValid : So (isOctadKey keyText)

public export
isLowerHex : Char -> Bool
isLowerHex c = (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f')

public export
uuidShape : List Char -> Nat -> Bool
uuidShape [] n = n == 36
uuidShape (c :: cs) n =
  (if n == 8 || n == 13 || n == 18 || n == 23 then c == '-' else isLowerHex c)
  && uuidShape cs (S n)

||| The canonical text of a uuid: 8-4-4-4-12 lowercase hex digits.  The
||| version nibble is not judged: a chora id is opaque (ruling U1), minted
||| once by the registry, and carried, never re-derived.
public export
isChoraUuid : String -> Bool
isChoraUuid s = uuidShape (unpack s) 0

public export
record ChoraUuid where
  constructor MkChoraUuid
  uuidText : String
  0 uuidValid : So (isChoraUuid uuidText)

||| Where a chora uuid was read from.
public export
data ChoraSource : Type where
  ||| A row of hyperpolymath/chora-registry (authoritative).
  ChoraRegistry : ChoraSource
  ||| The repository's own `<repo>_chora.deed`, read only when the registry
  ||| has no row for it.
  RepoDeed : ChoraSource

||| A repository's identity: a minted uuid and its source, or the explicit
||| statement that none could be resolved.  Exactly two cases.
public export
data ChoraRef : Type where
  Mapped : ChoraUuid -> ChoraSource -> ChoraRef
  Unmapped : ChoraRef

||| The repository an octad is about.  `label` is the repository name, kept
||| for display; it is never an id.
public export
record RepoRef where
  constructor MkRepoRef
  label : String
  0 labelNonEmpty : So (label /= "")
  chora : ChoraRef

||| No string occurs twice.  (The helpers in this module are written out
||| rather than taken from Data.List, whose `nub`, `isPrefixOf` and `lookup`
||| are not `public export` and so cannot be evaluated by the type checker.)
public export
noRepeats : List String -> Bool
noRepeats [] = True
noRepeats (k :: ks) = not (elem k ks) && noRepeats ks

public export
distinctKeys : List (String, String) -> Bool
distinctKeys kvs = noRepeats (map fst kvs)

||| A JSON object of string values, with no key given twice.
public export
record StringMap where
  constructor MkStringMap
  entries : List (String, String)
  0 distinct : So (distinctKeys entries)

public export
startsWith : List Char -> List Char -> Bool
startsWith [] _ = True
startsWith (_ :: _) [] = False
startsWith (p :: ps) (c :: cs) = p == c && startsWith ps cs

public export
isReservedKey : String -> Bool
isReservedKey k = startsWith (unpack "verisim:") (unpack k)

public export
noReservedKey : List (String, String) -> Bool
noReservedKey kvs = all (\kv => not (isReservedKey (fst kv))) kvs

||| User metadata: a string map with no key in the server's "verisim:"
||| namespace (the server keeps `repo` there).
public export
record UserMetadata where
  constructor MkUserMetadata
  metaEntries : List (String, String)
  0 metaDistinct : So (distinctKeys metaEntries)
  0 metaUnreserved : So (noReservedKey metaEntries)

--------------------------------------------------------------------------------
-- The write shape
--------------------------------------------------------------------------------

||| The document modality as written: a body is only accepted with a title.
public export
data DocumentW : Type where
  TitleOnly : (title : String) -> DocumentW
  TitleAndBody : (title : String) -> (body : String) -> DocumentW

public export
record TensorW where
  constructor MkTensorW
  shape : List Nat
  values : List Double

public export
record ProvenanceW where
  constructor MkProvenanceW
  eventType : String
  actor : String
  source : Maybe String
  description : String

public export
record SpatialW where
  constructor MkSpatialW
  latitude : Double
  longitude : Double
  altitude : Maybe Double
  geometryType : Maybe String
  srid : Maybe Nat
  properties : Maybe StringMap

||| What a writer sends.  Every field is optional; `id` lets a writer choose
||| the key (ECHIDNA's content-addressed proof identity), otherwise the server
||| mints one.
public export
record OctadWrite where
  constructor MkOctadWrite
  octadId : Maybe OctadKey
  repo : Maybe RepoRef
  document : Maybe DocumentW
  embedding : Maybe (List Double)
  types : Maybe (List String)
  properties : Maybe StringMap
  relationships : Maybe (List (String, String))
  tensor : Maybe TensorW
  provenance : Maybe ProvenanceW
  spatial : Maybe SpatialW
  metadata : Maybe UserMetadata

--------------------------------------------------------------------------------
-- The read shape
--------------------------------------------------------------------------------

public export
record StatusR where
  constructor MkStatusR
  createdAt : String
  modifiedAt : String
  version : Nat

public export
record DocumentR where
  constructor MkDocumentR
  title : String
  body : String

public export
record SemanticR where
  constructor MkSemanticR
  semTypes : List String
  semProperties : StringMap

public export
record SpatialR where
  constructor MkSpatialR
  latitude : Double
  longitude : Double
  altitude : Maybe Double
  geometryType : String
  srid : Nat
  properties : StringMap

public export
isJustB : Maybe a -> Bool
isJustB (Just _) = True
isJustB Nothing = False

||| The flags agree with the content: each `has_*` is true exactly when that
||| modality's content is present (provenance: when the chain is non-empty).
public export
flagsAgree : (hasGraph, hasVector, hasTensor, hasSemantic, hasDocument,
              hasProvenance, hasSpatial : Bool) ->
             (chainLength : Nat) ->
             (rels : Maybe (List (String, String))) ->
             (emb : Maybe (List Double)) ->
             (ten : Maybe TensorW) ->
             (sem : Maybe SemanticR) ->
             (doc : Maybe DocumentR) ->
             (spa : Maybe SpatialR) -> Bool
flagsAgree g v t s d p sp n rels emb ten sem doc spa =
  g == isJustB rels && v == isJustB emb && t == isJustB ten
  && s == isJustB sem && d == isJustB doc && p == (n > 0)
  && sp == isJustB spa

||| What `GET /api/v1/octads/{id}` returns: the summary the list endpoint
||| has always returned, then the stored content of each modality.  The
||| erased proof makes a lying flag unrepresentable.
public export
record OctadRead where
  constructor MkOctadRead
  octadId : OctadKey
  status : StatusR
  hasGraph : Bool
  hasVector : Bool
  hasTensor : Bool
  hasSemantic : Bool
  hasDocument : Bool
  hasProvenance : Bool
  hasSpatial : Bool
  versionCount : Nat
  provenanceChainLength : Nat
  repo : Maybe RepoRef
  document : Maybe DocumentR
  embedding : Maybe (List Double)
  semantic : Maybe SemanticR
  relationships : Maybe (List (String, String))
  tensor : Maybe TensorW
  spatial : Maybe SpatialR
  metadata : UserMetadata
  0 flagsOk : So (flagsAgree hasGraph hasVector hasTensor hasSemantic
                             hasDocument hasProvenance hasSpatial
                             provenanceChainLength relationships embedding
                             tensor semantic document spatial)

--------------------------------------------------------------------------------
-- Decoding primitives
--------------------------------------------------------------------------------

public export
errOf : Either DecodeError a -> Maybe DecodeError
errOf (Left e) = Just e
errOf (Right _) = Nothing

||| `null` means absent for an optional field.
public export
optional : (JValue -> Either DecodeError a) -> JValue -> Either DecodeError (Maybe a)
optional _ JNull = Right Nothing
optional dec v = map Just (dec v)

public export
dString : String -> JValue -> Either DecodeError String
dString _ (JString s) = Right s
dString f _ = Left (WrongType f)

public export
dBool : String -> JValue -> Either DecodeError Bool
dBool _ (JBool b) = Right b
dBool f _ = Left (WrongType f)

||| A number field (f32 or f64 on the Rust side): an integer is accepted.
public export
dNumber : String -> JValue -> Either DecodeError Double
dNumber _ (JInt i) = Right (cast i)
dNumber _ (JFrac d) = Right d
dNumber f _ = Left (WrongType f)

||| A non-negative integer no greater than `bound`.
public export
dNat : (bound : Integer) -> String -> JValue -> Either DecodeError Nat
dNat bound f (JInt i) =
  if i >= 0 && i <= bound then Right (integerToNat i) else Left (OutOfRange f)
dNat _ f _ = Left (WrongType f)

public export
u32Max : Integer
u32Max = 4294967295

public export
u64Max : Integer
u64Max = 18446744073709551615

public export
dList : (JValue -> Either DecodeError a) -> List JValue -> Either DecodeError (List a)
dList _ [] = Right []
dList dec (x :: xs) = do
  y <- dec x
  ys <- dList dec xs
  Right (y :: ys)

public export
dArray : String -> (JValue -> Either DecodeError a) -> JValue -> Either DecodeError (List a)
dArray _ dec (JArray xs) = dList dec xs
dArray f _ _ = Left (WrongType f)

public export
dPair : String -> JValue -> Either DecodeError (String, String)
dPair _ (JArray [JString a, JString b]) = Right (a, b)
dPair f _ = Left (WrongType f)

public export
dOctadKey : String -> JValue -> Either DecodeError OctadKey
dOctadKey _ (JString s) = case decideSo (isOctadKey s) of
  Left ok => Right (MkOctadKey s ok)
  Right _ => Left (BadOctadKey s)
dOctadKey f _ = Left (WrongType f)

public export
dChoraUuid : JValue -> Either DecodeError ChoraUuid
dChoraUuid (JString s) = case decideSo (isChoraUuid s) of
  Left ok => Right (MkChoraUuid s ok)
  Right _ => Left (BadChoraUuid s)
dChoraUuid _ = Left (WrongType "uuid")

public export
dChoraSource : JValue -> Either DecodeError ChoraSource
dChoraSource (JString "chora-registry") = Right ChoraRegistry
dChoraSource (JString "repo-deed") = Right RepoDeed
dChoraSource (JString s) = Left (BadChoraSource s)
dChoraSource _ = Left (WrongType "source")

||| Read the members of a string map in order, refusing a repeated key and
||| any value that is not a string.
public export
mapEntries : String -> List String -> List (String, JValue) -> Either DecodeError (List (String, String))
mapEntries _ _ [] = Right []
mapEntries f seen ((k, v) :: rest) =
  if elem k seen then Left (DuplicateKey k) else
    case v of
      JString s => do
        more <- mapEntries f (k :: seen) rest
        Right ((k, s) :: more)
      _ => Left (WrongType f)

public export
dStringMap : String -> JValue -> Either DecodeError StringMap
dStringMap f (JObject kvs) = do
  es <- mapEntries f [] kvs
  case decideSo (distinctKeys es) of
    Left ok => Right (MkStringMap es ok)
    Right _ => Left (WrongType f) -- unreachable: mapEntries refused repeats
dStringMap f _ = Left (WrongType f)

public export
firstReserved : List (String, String) -> Maybe String
firstReserved [] = Nothing
firstReserved ((k, _) :: rest) = if isReservedKey k then Just k else firstReserved rest

public export
dUserMetadata : String -> JValue -> Either DecodeError UserMetadata
dUserMetadata f (JObject kvs) = do
  es <- mapEntries f [] kvs
  case firstReserved es of
    Just k => Left (ReservedMetadataKey k)
    Nothing => case decideSo (distinctKeys es) of
      Right _ => Left (WrongType f) -- unreachable: mapEntries refused repeats
      Left d => case decideSo (noReservedKey es) of
        Left u => Right (MkUserMetadata es d u)
        Right _ => Left (WrongType f) -- unreachable: firstReserved found none

dUserMetadata f _ = Left (WrongType f)

||| Walk an object's members in document order, as serde does: an unknown
||| key or a repeated key is refused when reached, before its value; a bad
||| value is refused when reached.  `check` judges one member; it answers
||| `Just (UnknownField k)` for a key the shape does not define.
public export
walkObject : (check : String -> JValue -> Maybe DecodeError) ->
             (seen : List String) -> List (String, JValue) -> Maybe DecodeError
walkObject _ _ [] = Nothing
walkObject check seen ((k, v) :: rest) =
  if elem k seen
     then Just (DuplicateField k)
     else case check k v of
       Just e => Just e
       Nothing => walkObject check (k :: seen) rest

||| The value of the first member named `name`.  (Defined here, public, so
||| that the type checker can evaluate it.)
public export
lookupField : String -> List (String, JValue) -> Maybe JValue
lookupField _ [] = Nothing
lookupField name ((k, v) :: rest) = if k == name then Just v else lookupField name rest

public export
optField : String -> (JValue -> Either DecodeError a) -> List (String, JValue) ->
           Either DecodeError (Maybe a)
optField name dec kvs = case lookupField name kvs of
  Nothing => Right Nothing
  Just v => optional dec v

public export
reqField : String -> (JValue -> Either DecodeError a) -> List (String, JValue) ->
           Either DecodeError a
reqField name dec kvs = case lookupField name kvs of
  Nothing => Left (MissingField name)
  Just v => dec v

||| Judge every member, then build: the shared frame of every object decoder.
public export
object : String -> (String -> JValue -> Maybe DecodeError) ->
         (List (String, JValue) -> Either DecodeError a) ->
         JValue -> Either DecodeError a
object place check build (JObject kvs) = case walkObject check [] kvs of
  Just e => Left e
  Nothing => build kvs
object place _ _ _ = Left (ExpectedObject place)

--------------------------------------------------------------------------------
-- RepoRef
--------------------------------------------------------------------------------

public export
mappedCheck : String -> JValue -> Maybe DecodeError
mappedCheck "uuid" v = errOf (dChoraUuid v)
mappedCheck "source" v = errOf (dChoraSource v)
mappedCheck k _ = Just (UnknownField k)

public export
dMapped : JValue -> Either DecodeError ChoraRef
dMapped = object "mapped" mappedCheck $ \kvs => do
  u <- reqField "uuid" dChoraUuid kvs
  s <- reqField "source" dChoraSource kvs
  Right (Mapped u s)

||| "unmapped", or an object whose one member is "mapped".  As serde reads
||| it: the "mapped" value is judged before any member after it.
public export
dChora : JValue -> Either DecodeError ChoraRef
dChora (JString "unmapped") = Right Unmapped
dChora (JObject (("mapped", v) :: rest)) = do
  c <- dMapped v
  case rest of
    [] => Right c
    _ => Left BadChora
dChora _ = Left BadChora

public export
dLabel : JValue -> Either DecodeError String
dLabel (JString s) = if s == "" then Left EmptyRepoLabel else Right s
dLabel _ = Left (WrongType "label")

public export
repoCheck : String -> JValue -> Maybe DecodeError
repoCheck "label" v = errOf (dLabel v)
repoCheck "chora" v = errOf (dChora v)
repoCheck k _ = Just (UnknownField k)

public export
dRepo : JValue -> Either DecodeError RepoRef
dRepo = object "repo" repoCheck $ \kvs => do
  l <- reqField "label" dLabel kvs
  c <- reqField "chora" dChora kvs
  case decideSo (l /= "") of
    Left ok => Right (MkRepoRef l ok c)
    Right _ => Left EmptyRepoLabel

--------------------------------------------------------------------------------
-- Nested write members
--------------------------------------------------------------------------------

public export
tensorCheck : String -> JValue -> Maybe DecodeError
tensorCheck "shape" v = errOf (dArray "shape" (dNat u64Max "shape") v)
tensorCheck "data" v = errOf (dArray "data" (dNumber "data") v)
tensorCheck k _ = Just (UnknownField k)

public export
dTensor : JValue -> Either DecodeError TensorW
dTensor = object "tensor" tensorCheck $ \kvs => do
  s <- reqField "shape" (dArray "shape" (dNat u64Max "shape")) kvs
  d <- reqField "data" (dArray "data" (dNumber "data")) kvs
  Right (MkTensorW s d)

public export
provenanceCheck : String -> JValue -> Maybe DecodeError
provenanceCheck "event_type" v = errOf (dString "event_type" v)
provenanceCheck "actor" v = errOf (dString "actor" v)
provenanceCheck "source" v = errOf (optional (dString "source") v)
provenanceCheck "description" v = errOf (dString "description" v)
provenanceCheck k _ = Just (UnknownField k)

public export
dProvenance : JValue -> Either DecodeError ProvenanceW
dProvenance = object "provenance" provenanceCheck $ \kvs => do
  e <- reqField "event_type" (dString "event_type") kvs
  a <- reqField "actor" (dString "actor") kvs
  s <- optField "source" (dString "source") kvs
  d <- reqField "description" (dString "description") kvs
  Right (MkProvenanceW e a s d)

public export
spatialWCheck : String -> JValue -> Maybe DecodeError
spatialWCheck "latitude" v = errOf (dNumber "latitude" v)
spatialWCheck "longitude" v = errOf (dNumber "longitude" v)
spatialWCheck "altitude" v = errOf (optional (dNumber "altitude") v)
spatialWCheck "geometry_type" v = errOf (optional (dString "geometry_type") v)
spatialWCheck "srid" v = errOf (optional (dNat u32Max "srid") v)
spatialWCheck "properties" v = errOf (optional (dStringMap "properties") v)
spatialWCheck k _ = Just (UnknownField k)

public export
dSpatialW : JValue -> Either DecodeError SpatialW
dSpatialW = object "spatial" spatialWCheck $ \kvs => do
  la <- reqField "latitude" (dNumber "latitude") kvs
  lo <- reqField "longitude" (dNumber "longitude") kvs
  al <- optField "altitude" (dNumber "altitude") kvs
  g <- optField "geometry_type" (dString "geometry_type") kvs
  sr <- optField "srid" (dNat u32Max "srid") kvs
  p <- optField "properties" (dStringMap "properties") kvs
  Right (MkSpatialW la lo al g sr p)

--------------------------------------------------------------------------------
-- decodeWrite
--------------------------------------------------------------------------------

public export
writeCheck : String -> JValue -> Maybe DecodeError
writeCheck "id" v = errOf (optional (dOctadKey "id") v)
writeCheck "repo" v = errOf (optional dRepo v)
writeCheck "title" v = errOf (optional (dString "title") v)
writeCheck "body" v = errOf (optional (dString "body") v)
writeCheck "embedding" v = errOf (optional (dArray "embedding" (dNumber "embedding")) v)
writeCheck "types" v = errOf (optional (dArray "types" (dString "types")) v)
writeCheck "properties" v = errOf (optional (dStringMap "properties") v)
writeCheck "relationships" v = errOf (optional (dArray "relationships" (dPair "relationships")) v)
writeCheck "tensor" v = errOf (optional dTensor v)
writeCheck "provenance" v = errOf (optional dProvenance v)
writeCheck "spatial" v = errOf (optional dSpatialW v)
writeCheck "metadata" v = errOf (optional (dUserMetadata "metadata") v)
writeCheck k _ = Just (UnknownField k)

public export
mkDocument : Maybe String -> Maybe String -> Either DecodeError (Maybe DocumentW)
mkDocument Nothing Nothing = Right Nothing
mkDocument Nothing (Just _) = Left BodyWithoutTitle
mkDocument (Just t) Nothing = Right (Just (TitleOnly t))
mkDocument (Just t) (Just b) = Right (Just (TitleAndBody t b))

public export
decodeWrite : JValue -> Either DecodeError OctadWrite
decodeWrite = object "octad" writeCheck $ \kvs => do
  i <- optField "id" (dOctadKey "id") kvs
  r <- optField "repo" dRepo kvs
  t <- optField "title" (dString "title") kvs
  b <- optField "body" (dString "body") kvs
  e <- optField "embedding" (dArray "embedding" (dNumber "embedding")) kvs
  ty <- optField "types" (dArray "types" (dString "types")) kvs
  pr <- optField "properties" (dStringMap "properties") kvs
  rl <- optField "relationships" (dArray "relationships" (dPair "relationships")) kvs
  te <- optField "tensor" dTensor kvs
  pv <- optField "provenance" dProvenance kvs
  sp <- optField "spatial" dSpatialW kvs
  md <- optField "metadata" (dUserMetadata "metadata") kvs
  d <- mkDocument t b
  Right (MkOctadWrite i r d e ty pr rl te pv sp md)

--------------------------------------------------------------------------------
-- decodeRead
--------------------------------------------------------------------------------

public export
statusCheck : String -> JValue -> Maybe DecodeError
statusCheck "created_at" v = errOf (dString "created_at" v)
statusCheck "modified_at" v = errOf (dString "modified_at" v)
statusCheck "version" v = errOf (dNat u64Max "version" v)
statusCheck k _ = Just (UnknownField k)

public export
dStatus : JValue -> Either DecodeError StatusR
dStatus = object "status" statusCheck $ \kvs => do
  c <- reqField "created_at" (dString "created_at") kvs
  m <- reqField "modified_at" (dString "modified_at") kvs
  v <- reqField "version" (dNat u64Max "version") kvs
  Right (MkStatusR c m v)

public export
documentRCheck : String -> JValue -> Maybe DecodeError
documentRCheck "title" v = errOf (dString "title" v)
documentRCheck "body" v = errOf (dString "body" v)
documentRCheck k _ = Just (UnknownField k)

public export
dDocumentR : JValue -> Either DecodeError DocumentR
dDocumentR = object "document" documentRCheck $ \kvs => do
  t <- reqField "title" (dString "title") kvs
  b <- reqField "body" (dString "body") kvs
  Right (MkDocumentR t b)

public export
semanticRCheck : String -> JValue -> Maybe DecodeError
semanticRCheck "types" v = errOf (dArray "types" (dString "types") v)
semanticRCheck "properties" v = errOf (dStringMap "properties" v)
semanticRCheck k _ = Just (UnknownField k)

public export
dSemanticR : JValue -> Either DecodeError SemanticR
dSemanticR = object "semantic" semanticRCheck $ \kvs => do
  t <- reqField "types" (dArray "types" (dString "types")) kvs
  p <- reqField "properties" (dStringMap "properties") kvs
  Right (MkSemanticR t p)

public export
spatialRCheck : String -> JValue -> Maybe DecodeError
spatialRCheck "latitude" v = errOf (dNumber "latitude" v)
spatialRCheck "longitude" v = errOf (dNumber "longitude" v)
spatialRCheck "altitude" v = errOf (optional (dNumber "altitude") v)
spatialRCheck "geometry_type" v = errOf (dString "geometry_type" v)
spatialRCheck "srid" v = errOf (dNat u32Max "srid" v)
spatialRCheck "properties" v = errOf (dStringMap "properties" v)
spatialRCheck k _ = Just (UnknownField k)

public export
dSpatialR : JValue -> Either DecodeError SpatialR
dSpatialR = object "spatial" spatialRCheck $ \kvs => do
  la <- reqField "latitude" (dNumber "latitude") kvs
  lo <- reqField "longitude" (dNumber "longitude") kvs
  al <- optField "altitude" (dNumber "altitude") kvs
  g <- reqField "geometry_type" (dString "geometry_type") kvs
  sr <- reqField "srid" (dNat u32Max "srid") kvs
  p <- reqField "properties" (dStringMap "properties") kvs
  Right (MkSpatialR la lo al g sr p)

public export
readCheck : String -> JValue -> Maybe DecodeError
readCheck "id" v = errOf (dOctadKey "id" v)
readCheck "status" v = errOf (dStatus v)
readCheck "has_graph" v = errOf (dBool "has_graph" v)
readCheck "has_vector" v = errOf (dBool "has_vector" v)
readCheck "has_tensor" v = errOf (dBool "has_tensor" v)
readCheck "has_semantic" v = errOf (dBool "has_semantic" v)
readCheck "has_document" v = errOf (dBool "has_document" v)
readCheck "has_provenance" v = errOf (dBool "has_provenance" v)
readCheck "has_spatial" v = errOf (dBool "has_spatial" v)
readCheck "version_count" v = errOf (dNat u64Max "version_count" v)
readCheck "provenance_chain_length" v = errOf (dNat u64Max "provenance_chain_length" v)
readCheck "repo" v = errOf (optional dRepo v)
readCheck "document" v = errOf (optional dDocumentR v)
readCheck "embedding" v = errOf (optional (dArray "embedding" (dNumber "embedding")) v)
readCheck "semantic" v = errOf (optional dSemanticR v)
readCheck "relationships" v = errOf (optional (dArray "relationships" (dPair "relationships")) v)
readCheck "tensor" v = errOf (optional dTensor v)
readCheck "spatial" v = errOf (optional dSpatialR v)
readCheck "metadata" v = errOf (dUserMetadata "metadata" v)
readCheck k _ = Just (UnknownField k)

||| The first modality whose flag disagrees with its content, in the order
||| the flags are declared.
public export
firstMismatch : (hasGraph, hasVector, hasTensor, hasSemantic, hasDocument,
                 hasProvenance, hasSpatial : Bool) ->
                (chainLength : Nat) ->
                Maybe (List (String, String)) -> Maybe (List Double) ->
                Maybe TensorW -> Maybe SemanticR -> Maybe DocumentR ->
                Maybe SpatialR -> DecodeError
firstMismatch g v t s d p sp n rels emb ten sem doc spa =
  if g /= isJustB rels then FlagMismatch "graph"
  else if v /= isJustB emb then FlagMismatch "vector"
  else if t /= isJustB ten then FlagMismatch "tensor"
  else if s /= isJustB sem then FlagMismatch "semantic"
  else if d /= isJustB doc then FlagMismatch "document"
  else if p /= (n > 0) then FlagMismatch "provenance"
  else FlagMismatch "spatial"

public export
decodeRead : JValue -> Either DecodeError OctadRead
decodeRead = object "octad" readCheck $ \kvs => do
  i <- reqField "id" (dOctadKey "id") kvs
  st <- reqField "status" dStatus kvs
  g <- reqField "has_graph" (dBool "has_graph") kvs
  v <- reqField "has_vector" (dBool "has_vector") kvs
  t <- reqField "has_tensor" (dBool "has_tensor") kvs
  s <- reqField "has_semantic" (dBool "has_semantic") kvs
  d <- reqField "has_document" (dBool "has_document") kvs
  p <- reqField "has_provenance" (dBool "has_provenance") kvs
  sp <- reqField "has_spatial" (dBool "has_spatial") kvs
  vc <- reqField "version_count" (dNat u64Max "version_count") kvs
  pl <- reqField "provenance_chain_length" (dNat u64Max "provenance_chain_length") kvs
  r <- optField "repo" dRepo kvs
  doc <- optField "document" dDocumentR kvs
  emb <- optField "embedding" (dArray "embedding" (dNumber "embedding")) kvs
  sem <- optField "semantic" dSemanticR kvs
  rel <- optField "relationships" (dArray "relationships" (dPair "relationships")) kvs
  ten <- optField "tensor" dTensor kvs
  spa <- optField "spatial" dSpatialR kvs
  md <- reqField "metadata" (dUserMetadata "metadata") kvs
  case decideSo (flagsAgree g v t s d p sp pl rel emb ten sem doc spa) of
    Left ok => Right (MkOctadRead i st g v t s d p sp vc pl r doc emb sem rel ten spa md ok)
    Right _ => Left (firstMismatch g v t s d p sp pl rel emb ten sem doc spa)
