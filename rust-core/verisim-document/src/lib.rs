// SPDX-License-Identifier: MPL-2.0
// Copyright (c) Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>
//! VeriSim Document Modality
//!
//! Full-text search via Tantivy.
//! Implements Marr's Computational Level: "What text matches?"

#![forbid(unsafe_code)]
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tantivy::collector::TopDocs;
use tantivy::query::{AllQuery, PhraseQuery, QueryParser};
use tantivy::schema::{Field, FieldType, Schema, Value, STORED, STRING, TEXT};
use tantivy::snippet::SnippetGenerator;
use tantivy::{
    Index, IndexReader, IndexSettings, IndexWriter, ReloadPolicy, TantivyDocument, Term,
};
use thiserror::Error;
use tokio::sync::RwLock;

/// Document modality errors
#[derive(Error, Debug)]
pub enum DocumentError {
    #[error("Index error: {0}")]
    IndexError(String),

    #[error("Document not found: {0}")]
    NotFound(String),

    #[error("Query parse error: {0}")]
    QueryError(String),

    #[error("Schema error: {0}")]
    SchemaError(String),

    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),
}

impl From<tantivy::TantivyError> for DocumentError {
    fn from(e: tantivy::TantivyError) -> Self {
        DocumentError::IndexError(e.to_string())
    }
}

impl From<tantivy::query::QueryParserError> for DocumentError {
    fn from(e: tantivy::query::QueryParserError) -> Self {
        DocumentError::QueryError(e.to_string())
    }
}

impl From<tantivy::directory::error::OpenDirectoryError> for DocumentError {
    fn from(e: tantivy::directory::error::OpenDirectoryError) -> Self {
        DocumentError::IoError(std::io::Error::other(e.to_string()))
    }
}

/// A document for full-text indexing
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Document {
    /// Unique identifier (matches Octad entity ID)
    pub id: String,
    /// Document title
    pub title: String,
    /// Main content body
    pub body: String,
    /// Additional searchable fields
    pub fields: HashMap<String, String>,
    /// Non-searchable metadata
    pub metadata: HashMap<String, String>,
}

impl Document {
    /// Create a new document
    pub fn new(id: impl Into<String>, title: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            body: body.into(),
            fields: HashMap::new(),
            metadata: HashMap::new(),
        }
    }

    /// Add a searchable field
    pub fn with_field(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.fields.insert(key.into(), value.into());
        self
    }

    /// Add metadata
    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }
}

/// Search result with score and highlights
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    /// Document ID
    pub id: String,
    /// Relevance score
    pub score: f32,
    /// Document title
    pub title: String,
    /// Snippet with highlights
    pub snippet: Option<String>,
}

/// Document store trait for cross-modal consistency
#[allow(clippy::double_must_use)] // async-trait adds a bare #[must_use] to boxed futures
#[async_trait]
pub trait DocumentStore: Send + Sync {
    /// Index a document
    async fn index(&self, doc: &Document) -> Result<(), DocumentError>;

    /// Search documents
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchResult>, DocumentError>;

    /// Get document by ID
    async fn get(&self, id: &str) -> Result<Option<Document>, DocumentError>;

    /// Delete document by ID
    async fn delete(&self, id: &str) -> Result<(), DocumentError>;

    /// Commit pending changes
    async fn commit(&self) -> Result<(), DocumentError>;
}

/// Schema fields for Tantivy
struct DocumentSchema {
    id: Field,
    /// Whether identifiers are indexed whole. Indexes created before 2026-12-25
    /// split them into words; they keep their schema, and
    /// `TantivyDocumentStore::remove_from_index` allows for it.
    exact_id: bool,
    title: Field,
    body: Field,
}

impl DocumentSchema {
    /// The schema given to a new index.
    fn create() -> Schema {
        let mut builder = Schema::builder();
        builder.add_text_field("id", STRING | STORED);
        builder.add_text_field("title", TEXT | STORED);
        builder.add_text_field("body", TEXT | STORED);
        builder.build()
    }

    /// Find the fields in the schema the index was created with.
    fn of(index: &Index) -> Result<Self, DocumentError> {
        let schema = index.schema();
        let field = |name| {
            schema
                .get_field(name)
                .map_err(|e| DocumentError::SchemaError(e.to_string()))
        };
        let id = field("id")?;
        let exact_id = match schema.get_field_entry(id).field_type() {
            FieldType::Str(options) => options
                .get_indexing_options()
                .is_some_and(|indexing| indexing.tokenizer() == "raw"),
            _ => return Err(DocumentError::SchemaError("id is not a text field".into())),
        };
        Ok(Self {
            id,
            exact_id,
            title: field("title")?,
            body: field("body")?,
        })
    }
}

/// Tantivy-backed document store
pub struct TantivyDocumentStore {
    schema: DocumentSchema,
    index: Index,
    writer: Arc<RwLock<IndexWriter>>,
    reader: IndexReader,
    documents: Arc<RwLock<HashMap<String, Document>>>,
}

impl TantivyDocumentStore {
    /// Create an in-memory store
    pub fn in_memory() -> Result<Self, DocumentError> {
        let index = Index::create_in_ram(DocumentSchema::create());
        let schema = DocumentSchema::of(&index)?;
        let writer = index.writer(50_000_000)?;
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::OnCommitWithDelay)
            .try_into()?;

        Ok(Self {
            schema,
            index,
            writer: Arc::new(RwLock::new(writer)),
            reader,
            documents: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    /// Create a persistent store.
    ///
    /// On open, all existing documents are scanned from the Tantivy index into
    /// the in-memory HashMap so that `get()` returns documents that were indexed
    /// in previous sessions.
    ///
    /// An index created by an earlier version is used as it is, not converted.
    pub fn persistent(path: impl AsRef<Path>) -> Result<Self, DocumentError> {
        std::fs::create_dir_all(path.as_ref())?;
        let dir = tantivy::directory::MmapDirectory::open(path)?;
        let index = if Index::exists(&dir).map_err(tantivy::TantivyError::from)? {
            Index::open(dir)?
        } else {
            Index::create(dir, DocumentSchema::create(), IndexSettings::default())?
        };
        let schema = DocumentSchema::of(&index)?;
        let writer = index.writer(50_000_000)?;
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::OnCommitWithDelay)
            .try_into()?;

        // Reload all stored documents from the Tantivy index into the in-memory
        // cache so that get() works after restart.
        let mut documents = HashMap::new();
        let mut repeated = Vec::new();
        let searcher = reader.searcher();
        for segment_reader in searcher.segment_readers() {
            let store_reader = segment_reader
                .get_store_reader(1)
                .map_err(|e| DocumentError::IndexError(format!("store reader: {e}")))?;
            for doc_id in 0..segment_reader.max_doc() {
                if segment_reader.is_deleted(doc_id) {
                    continue;
                }
                if let Ok(tantivy_doc) = store_reader.get::<TantivyDocument>(doc_id) {
                    let extract = |field: Field| -> String {
                        tantivy_doc
                            .get_first(field)
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string()
                    };
                    let id_val = extract(schema.id);
                    let title_val = extract(schema.title);
                    let body_val = extract(schema.body);

                    if !id_val.is_empty() {
                        let document = Document::new(id_val.clone(), title_val, body_val);
                        if documents.insert(id_val.clone(), document).is_some() {
                            repeated.push(id_val);
                        }
                    }
                }
            }
        }

        if !repeated.is_empty() {
            tracing::error!(
                ids = ?repeated,
                "An earlier version stored these documents more than once, and which text is the \
                 newest cannot be told from the index. Write each of them again to correct it"
            );
        }

        tracing::info!(
            count = documents.len(),
            "Loaded document store from Tantivy index"
        );

        Ok(Self {
            schema,
            index,
            writer: Arc::new(RwLock::new(writer)),
            reader,
            documents: Arc::new(RwLock::new(documents)),
        })
    }

    /// Remove one document from the index and leave every other one searchable.
    fn remove_from_index(
        &self,
        writer: &IndexWriter,
        documents: &HashMap<String, Document>,
        id: &str,
    ) -> Result<(), DocumentError> {
        if self.schema.exact_id {
            writer.delete_term(Term::from_field_text(self.schema.id, id));
            return Ok(());
        }
        if !documents.contains_key(id) {
            return Ok(());
        }

        // The words of this identifier can occur in another one ("report" in
        // "report-2024"), so put back what the query removes besides.
        let words = self.id_words(id)?;
        let mut terms: Vec<Term> = words
            .iter()
            .map(|word| Term::from_field_text(self.schema.id, word))
            .collect();
        match terms.len() {
            // No words, as when the identifier is a single one of over 40
            // characters: the index cannot address it, so remove everything and
            // put the rest back.
            0 => {
                writer.delete_query(Box::new(AllQuery))?;
            }
            1 => {
                writer.delete_term(terms.remove(0));
            }
            _ => {
                writer.delete_query(Box::new(PhraseQuery::new(terms)))?;
            }
        }
        for other in documents.values().filter(|other| other.id != id) {
            let other_words = self.id_words(&other.id)?;
            if words.is_empty() || other_words.windows(words.len()).any(|w| w == words) {
                writer.add_document(self.indexed_form(other))?;
            }
        }
        Ok(())
    }

    /// The words an index of an earlier version splits an identifier into.
    fn id_words(&self, id: &str) -> Result<Vec<String>, DocumentError> {
        let mut analyzer = self.index.tokenizer_for_field(self.schema.id)?;
        let mut stream = analyzer.token_stream(id);
        let mut words = Vec::new();
        while stream.advance() {
            words.push(stream.token().text.clone());
        }
        Ok(words)
    }

    fn indexed_form(&self, doc: &Document) -> TantivyDocument {
        let mut indexed = TantivyDocument::default();
        indexed.add_text(self.schema.id, &doc.id);
        indexed.add_text(self.schema.title, &doc.title);
        indexed.add_text(self.schema.body, &doc.body);
        indexed
    }
}

#[async_trait]
impl DocumentStore for TantivyDocumentStore {
    async fn index(&self, doc: &Document) -> Result<(), DocumentError> {
        let writer = self.writer.write().await;
        let mut documents = self.documents.write().await;
        self.remove_from_index(&writer, &documents, &doc.id)?;
        writer.add_document(self.indexed_form(doc))?;
        documents.insert(doc.id.clone(), doc.clone());
        Ok(())
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchResult>, DocumentError> {
        let searcher = self.reader.searcher();
        let query_parser =
            QueryParser::for_index(&self.index, vec![self.schema.title, self.schema.body]);

        let parsed_query = query_parser.parse_query(query)?;
        let top_docs =
            searcher.search(&parsed_query, &TopDocs::with_limit(limit).order_by_score())?;

        // Create snippet generator for body field
        let snippet_generator =
            SnippetGenerator::create(&searcher, &parsed_query, self.schema.body)?;

        let mut results = Vec::new();
        for (score, doc_address) in top_docs {
            let retrieved_doc: TantivyDocument = searcher.doc(doc_address)?;

            let id = retrieved_doc
                .get_first(self.schema.id)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            let title = retrieved_doc
                .get_first(self.schema.title)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            // Generate snippet with highlights
            let snippet = snippet_generator.snippet_from_doc(&retrieved_doc);
            let snippet_html = snippet.to_html();
            let snippet_text = if snippet_html.is_empty() {
                None
            } else {
                Some(snippet_html)
            };

            results.push(SearchResult {
                id,
                score,
                title,
                snippet: snippet_text,
            });
        }

        Ok(results)
    }

    async fn get(&self, id: &str) -> Result<Option<Document>, DocumentError> {
        Ok(self.documents.read().await.get(id).cloned())
    }

    async fn delete(&self, id: &str) -> Result<(), DocumentError> {
        let writer = self.writer.write().await;
        let mut documents = self.documents.write().await;
        self.remove_from_index(&writer, &documents, id)?;
        documents.remove(id);
        Ok(())
    }

    async fn commit(&self) -> Result<(), DocumentError> {
        self.writer.write().await.commit()?;
        self.reader.reload()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_index_and_search() {
        let store = TantivyDocumentStore::in_memory().unwrap();

        let doc1 = Document::new(
            "d1",
            "Rust Programming",
            "Rust is a systems programming language",
        );
        let doc2 = Document::new("d2", "Python Tutorial", "Python is great for beginners");

        store.index(&doc1).await.unwrap();
        store.index(&doc2).await.unwrap();
        store.commit().await.unwrap();

        let results = store.search("Rust", 10).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "d1");
    }

    async fn found(store: &TantivyDocumentStore, query: &str) -> Vec<String> {
        let mut ids: Vec<String> = store
            .search(query, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        ids.sort();
        ids
    }

    const UUID: &str = "550e8400-e29b-81d4-a716-446655440000";

    async fn write(store: &TantivyDocumentStore, id: &str, body: &str) {
        store.index(&Document::new(id, "t", body)).await.unwrap();
        store.commit().await.unwrap();
    }

    /// The schema of every index created before 2026-12-25.
    fn create_earlier_index(dir: &Path) {
        let mut builder = Schema::builder();
        for name in ["id", "title", "body"] {
            builder.add_text_field(name, TEXT | STORED);
        }
        drop(Index::create_in_dir(dir, builder.build()).unwrap());
    }

    async fn check_replacing(store: &TantivyDocumentStore) {
        write(store, UUID, "oldtext").await;
        write(store, UUID, "newtext").await;
        assert_eq!(found(store, "newtext").await, [UUID]);
        assert!(found(store, "oldtext").await.is_empty(), "old text found");
    }

    async fn check_deleting(store: &TantivyDocumentStore) {
        write(store, UUID, "gonetext").await;
        store.delete(UUID).await.unwrap();
        store.commit().await.unwrap();
        assert!(
            found(store, "gonetext").await.is_empty(),
            "deleted but found"
        );
    }

    /// "report" is one of the words of the other two identifiers.
    async fn check_neighbours(store: &TantivyDocumentStore) {
        write(store, "report-2024", "alpha").await;
        write(store, "annual report", "beta").await;
        write(store, "report", "gamma").await;
        store.delete("report").await.unwrap();
        store.commit().await.unwrap();
        assert!(found(store, "gamma").await.is_empty(), "deleted but found");
        assert_eq!(found(store, "alpha").await, ["report-2024"]);
        assert_eq!(found(store, "beta").await, ["annual report"]);
    }

    #[tokio::test]
    async fn a_replaced_text_is_no_longer_found() {
        check_replacing(&TantivyDocumentStore::in_memory().unwrap()).await;
    }

    #[tokio::test]
    async fn a_deleted_document_is_no_longer_found() {
        check_deleting(&TantivyDocumentStore::in_memory().unwrap()).await;
    }

    #[tokio::test]
    async fn deleting_a_document_leaves_those_with_a_similar_id() {
        check_neighbours(&TantivyDocumentStore::in_memory().unwrap()).await;
    }

    #[tokio::test]
    async fn an_index_of_an_earlier_version_is_corrected_as_it_is_written() {
        let dir = tempfile::tempdir().unwrap();
        create_earlier_index(dir.path());
        {
            let store = TantivyDocumentStore::persistent(dir.path()).unwrap();
            check_replacing(&store).await;
            check_neighbours(&store).await;
            // The earlier schema drops words of over 40 characters.
            let digest = "a1".repeat(32);
            write(&store, &digest, "first").await;
            write(&store, &digest, "second").await;
            assert!(found(&store, "first").await.is_empty(), "old text found");
            assert_eq!(found(&store, "second").await, [digest]);
            assert_eq!(found(&store, "newtext").await, [UUID]);
        }
        let store = TantivyDocumentStore::persistent(dir.path()).unwrap();
        assert_eq!(store.get(UUID).await.unwrap().unwrap().body, "newtext");
        assert!(store.get("report").await.unwrap().is_none());
        assert!(store.get("report-2024").await.unwrap().is_some());
        check_deleting(&store).await;
    }

    #[tokio::test]
    async fn updates_and_deletions_survive_many_restarts() {
        let dir = tempfile::tempdir().unwrap();
        for round in 0..5 {
            let store = TantivyDocumentStore::persistent(dir.path()).unwrap();
            if round > 0 {
                let kept = store.get(UUID).await.unwrap().unwrap();
                assert_eq!(kept.body, format!("round{}", round - 1));
                assert!(store.get("b").await.unwrap().is_none(), "deleted but back");
            }
            write(&store, UUID, &format!("round{round}")).await;
            write(&store, "b", "temporary").await;
            store.delete("b").await.unwrap();
            store.commit().await.unwrap();
        }
    }

    #[tokio::test]
    async fn test_search_with_snippets() {
        let store = TantivyDocumentStore::in_memory().unwrap();

        let doc = Document::new(
            "d1",
            "Rust Guide",
            "Rust is a systems programming language focused on safety and performance",
        );
        store.index(&doc).await.unwrap();
        store.commit().await.unwrap();

        let results = store.search("safety", 10).await.unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].snippet.is_some(), "Snippet should not be None");
        let snippet = results[0].snippet.as_ref().unwrap();
        assert!(
            snippet.contains("safety"),
            "Snippet should contain the search term"
        );
    }
}
