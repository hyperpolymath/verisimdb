// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>

//! Read-back over real HTTP: write an octad, `GET /api/v1/octads/{id}`, and
//! check the content that comes back is the content that went in.
//!
//! The server runs in-process on 127.0.0.1 with an ephemeral port, and every
//! request goes through a real socket.  Each body the server returns is also
//! judged by the octad schema's read decoder (`schema::decode_read`), so the
//! served shape is held to the same definition as the fixtures.

use serde_json::{json, Value};
use std::path::PathBuf;
use verisim_api::schema::decode_read;
use verisim_api::{build_router, mount_with_prefix, ApiConfig, AppState};

struct Server {
    base: String,
    client: reqwest::Client,
    /// Holds the stores under the `persistent` feature, one directory per test.
    _dir: tempfile::TempDir,
}

async fn start() -> Server {
    // reqwest is built without a default TLS provider; the binary installs
    // aws-lc-rs, so the test does too (it is not used for plain HTTP).
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().expect("data directory");
    let config = ApiConfig {
        vector_dimension: 3,
        persistence_dir: Some(dir.path().to_string_lossy().into_owned()),
        ..Default::default()
    };
    let prefix = config.version_prefix.clone();
    let state = AppState::new_async(config).await.expect("state");
    // Mounted as `serve()` mounts it, so the tested paths are the served ones.
    let app = mount_with_prefix(build_router(state), &prefix);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    Server {
        base: format!("http://{addr}{prefix}"),
        client: reqwest::Client::builder().build().expect("client"),
        _dir: dir,
    }
}

impl Server {
    async fn send(&self, method: reqwest::Method, path: &str, body: &str) -> (u16, Value) {
        let resp = self
            .client
            .request(method, format!("{}{path}", self.base))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .expect("request");
        let status = resp.status().as_u16();
        let text = resp.text().await.expect("body");
        let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, value)
    }

    async fn post(&self, body: &str) -> (u16, Value) {
        self.send(reqwest::Method::POST, "/octads", body).await
    }

    async fn put(&self, id: &str, body: &str) -> (u16, Value) {
        self.send(reqwest::Method::PUT, &format!("/octads/{id}"), body)
            .await
    }

    /// GET an octad, check the schema accepts the body, return it.
    async fn get(&self, id: &str) -> Value {
        let resp = self
            .client
            .get(format!("{}/octads/{id}", self.base))
            .send()
            .await
            .expect("request");
        assert_eq!(resp.status().as_u16(), 200, "GET {id}");
        let text = resp.text().await.expect("body");
        decode_read(&text)
            .unwrap_or_else(|e| panic!("served body refused by the schema: {e}\n{text}"));
        serde_json::from_str(&text).expect("json")
    }
}

/// The content a write supplied, in the read shape's terms.
fn expected_content(write: &Value) -> Value {
    let mut out = serde_json::Map::new();
    let w = write.as_object().expect("object");
    let some = |k: &str| w.get(k).filter(|v| !v.is_null()).cloned();
    if let Some(repo) = some("repo") {
        out.insert("repo".into(), repo);
    }
    if let Some(title) = some("title") {
        out.insert(
            "document".into(),
            json!({"title": title, "body": some("body").unwrap_or(json!(""))}),
        );
    }
    if let Some(e) = some("embedding") {
        out.insert("embedding".into(), e);
    }
    if some("types").is_some() || some("properties").is_some() {
        out.insert(
            "semantic".into(),
            json!({"types": some("types").unwrap_or(json!([])),
                   "properties": some("properties").unwrap_or(json!({}))}),
        );
    }
    if let Some(r) = some("relationships") {
        let mut rels: Vec<Value> = r.as_array().unwrap().clone();
        rels.sort_by_key(|v| v.to_string());
        rels.dedup();
        out.insert("relationships".into(), Value::Array(rels));
    }
    if let Some(t) = some("tensor") {
        out.insert("tensor".into(), t);
    }
    if let Some(s) = some("spatial") {
        let s = s.as_object().unwrap();
        let mut sp = json!({
            "latitude": s["latitude"],
            "longitude": s["longitude"],
            "geometry_type": s.get("geometry_type").filter(|v| !v.is_null()).cloned().unwrap_or(json!("Point")),
            "srid": s.get("srid").filter(|v| !v.is_null()).cloned().unwrap_or(json!(4326)),
            "properties": s.get("properties").filter(|v| !v.is_null()).cloned().unwrap_or(json!({})),
        });
        if let Some(a) = s.get("altitude").filter(|v| !v.is_null()) {
            sp["altitude"] = a.clone();
        }
        out.insert("spatial".into(), sp);
    }
    out.insert("metadata".into(), some("metadata").unwrap_or(json!({})));
    Value::Object(out)
}

/// The content fields of a read body (everything but the summary).
fn content_of(read: &Value) -> Value {
    let keep = [
        "repo",
        "document",
        "embedding",
        "semantic",
        "relationships",
        "tensor",
        "spatial",
        "metadata",
    ];
    Value::Object(
        read.as_object()
            .unwrap()
            .iter()
            .filter(|(k, _)| keep.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    )
}

/// Numbers compared by value (an integer written to an f32/f64 field reads
/// back as a float, `1` as `1.0`).
fn by_value(v: Value) -> Value {
    match v {
        Value::Number(n) => Value::from(n.as_f64().unwrap()),
        Value::Array(xs) => Value::Array(xs.into_iter().map(by_value).collect()),
        Value::Object(m) => Value::Object(m.into_iter().map(|(k, x)| (k, by_value(x))).collect()),
        other => other,
    }
}

fn full_write() -> Value {
    json!({
        "id": "readback-full",
        "repo": {"label": "panll",
                 "chora": {"mapped": {"uuid": "7c88fa4f-896d-8d24-8389-196be4697013",
                                      "source": "chora-registry"}}},
        "title": "Read-back",
        "body": "Everything written comes back.",
        "embedding": [0.5, -0.25, 1.0],
        "types": ["https://example.org/Document"],
        "properties": {"echidna:prover": "Lean", "colour": "blue"},
        "relationships": [["depends_on", "other-octad"], ["cites", "a-paper"]],
        "tensor": {"shape": [2, 2], "data": [1.0, 2.0, 3.0, 4.0]},
        "provenance": {"event_type": "created", "actor": "test", "description": "first write"},
        "spatial": {"latitude": 51.5, "longitude": -0.125, "altitude": 12.5,
                    "geometry_type": "Polygon", "srid": 27700,
                    "properties": {"region": "london"}},
        "metadata": {"source": "readback-test"}
    })
}

#[tokio::test]
async fn create_then_get_returns_the_written_content() {
    let s = start().await;
    let write = full_write();
    let (status, created) = s.post(&write.to_string()).await;
    assert_eq!(status, 201, "{created}");
    assert_eq!(created["id"], "readback-full", "the chosen id is honoured");

    let read = s.get("readback-full").await;
    assert_eq!(
        by_value(content_of(&read)),
        by_value(expected_content(&write))
    );
    for flag in [
        "has_graph",
        "has_vector",
        "has_tensor",
        "has_semantic",
        "has_document",
        "has_provenance",
        "has_spatial",
    ] {
        assert_eq!(read[flag], true, "{flag}");
    }
    assert_eq!(read["provenance_chain_length"], 1);
}

#[tokio::test]
async fn every_accepted_write_fixture_reads_back_as_written() {
    let s = start().await;
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/octad/write");
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with("accept-"))
        .collect();
    names.sort();
    assert!(names.len() >= 8);
    for name in &names {
        let text = std::fs::read_to_string(dir.join(name)).unwrap();
        let write: Value = serde_json::from_str(&text).unwrap();
        let (status, created) = s.post(&text).await;
        assert_eq!(status, 201, "{name}: {created}");
        let id = created["id"].as_str().unwrap().to_string();
        let read = s.get(&id).await;
        assert_eq!(
            by_value(content_of(&read)),
            by_value(expected_content(&write)),
            "{name}"
        );
    }
}

#[tokio::test]
async fn a_taken_or_used_key_is_refused_with_409() {
    let s = start().await;
    let body = json!({"id": "taken", "title": "first"}).to_string();
    assert_eq!(s.post(&body).await.0, 201);
    assert_eq!(s.post(&body).await.0, 409, "live key");

    let resp = s
        .client
        .delete(format!("{}/octads/taken", s.base))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "delete: {}", resp.status());
    assert_eq!(s.post(&body).await.0, 409, "a deleted key is not reused");
}

#[tokio::test]
async fn an_update_keeps_what_it_does_not_supply() {
    let s = start().await;
    let (status, _) = s.post(&full_write().to_string()).await;
    assert_eq!(status, 201);

    let update = json!({
        "repo": {"label": "panll", "chora": "unmapped"},
        "properties": {"colour": "green"},
        "metadata": {"second": "write"}
    });
    let (status, body) = s.put("readback-full", &update.to_string()).await;
    assert_eq!(status, 200, "{body}");

    let read = s.get("readback-full").await;
    assert_eq!(read["repo"], json!({"label": "panll", "chora": "unmapped"}));
    assert_eq!(
        read["semantic"],
        json!({"types": ["https://example.org/Document"], "properties": {"colour": "green"}}),
        "types are kept when only properties are written"
    );
    assert_eq!(
        read["metadata"],
        json!({"source": "readback-test", "second": "write"}),
        "metadata keys accumulate; later writes win"
    );
    assert_eq!(read["document"]["title"], "Read-back");

    let (status, _) = s
        .put("readback-full", &json!({"id": "another"}).to_string())
        .await;
    assert_eq!(status, 400, "a body id must name the octad in the path");
}

#[tokio::test]
async fn the_server_answers_refusals_as_the_schema_does() {
    let s = start().await;
    let cases: [(&str, u16); 7] = [
        ("[]", 422),
        ("{\"title\": 5}", 422),
        ("{not json", 400),
        ("{\"body\": \"no title\"}", 400),
        ("{\"title\": \"t\", \"metadata\": {\"verisim:repo\": \"x\"}}", 422),
        ("{\"title\": \"t\", \"title\": \"u\"}", 422),
        (
            "{\"title\": \"t\", \"spatial\": {\"latitude\": 1, \"longitude\": 2, \"geometry_type\": \"Circle\"}}",
            400,
        ),
    ];
    for (body, want) in cases {
        let (status, answer) = s.post(body).await;
        assert_eq!(status, want, "{body}: {answer}");
    }
    let resp = s
        .client
        .post(format!("{}/octads", s.base))
        .header("content-type", "text/plain")
        .body("{\"title\": \"t\"}")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 415);
}
