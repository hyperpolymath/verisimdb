// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>

//! The Rust half of the octad schema correspondence.
//!
//! Every fixture in `tests/fixtures/octad/` is judged by the serde types in
//! `verisim_api::schema`, and must reach the verdict the manifest records:
//! the same verdict the Idris type checker reaches for the same file
//! (`scripts/check-octad-schema.sh`).  An accepted fixture must also
//! round-trip: parsed, then serialised, it equals the fixture with its
//! `null` members (which mean "absent") removed.

use serde_json::Value;
use std::path::PathBuf;
use verisim_api::schema::{decode_read, decode_write};

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/octad")
}

fn strip_nulls(v: Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.into_iter()
                .filter(|(_, x)| !x.is_null())
                .map(|(k, x)| (k, strip_nulls(x)))
                .collect(),
        ),
        Value::Array(xs) => Value::Array(xs.into_iter().map(strip_nulls).collect()),
        other => other,
    }
}

/// Numbers compared by value: a JSON integer in an f32/f64 field is
/// re-serialised as a float (`1` becomes `1.0`), which is the same number.
fn numbers_as_f64(v: Value) -> Value {
    match v {
        Value::Number(n) => Value::from(n.as_f64().expect("finite fixture number")),
        Value::Object(m) => {
            Value::Object(m.into_iter().map(|(k, x)| (k, numbers_as_f64(x))).collect())
        }
        Value::Array(xs) => Value::Array(xs.into_iter().map(numbers_as_f64).collect()),
        other => other,
    }
}

struct Row {
    file: String,
    shape: String,
    verdict: String,
    rust_error: Option<String>,
}

fn manifest() -> Vec<Row> {
    let text = std::fs::read_to_string(fixtures_dir().join("manifest.jsonl"))
        .expect("manifest.jsonl is readable");
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).expect("manifest line is JSON"))
        .filter(|v| v.get("file").is_some())
        .map(|v| Row {
            file: v["file"].as_str().unwrap().to_string(),
            shape: v["shape"].as_str().unwrap().to_string(),
            verdict: v["verdict"].as_str().unwrap().to_string(),
            rust_error: v
                .get("rust_error")
                .and_then(|e| e.as_str())
                .map(String::from),
        })
        .collect()
}

#[test]
fn every_fixture_is_judged_as_the_manifest_records() {
    let rows = manifest();
    assert!(
        rows.len() >= 30,
        "manifest unexpectedly small: {}",
        rows.len()
    );
    let mut accepted = 0;
    let mut rejected = 0;
    for row in &rows {
        let text = std::fs::read_to_string(fixtures_dir().join(&row.file))
            .unwrap_or_else(|e| panic!("{}: {e}", row.file));
        let (verdict, reserialised) = match row.shape.as_str() {
            "write" => match decode_write(&text) {
                Ok(w) => (Ok(()), Some(serde_json::to_value(&w).unwrap())),
                Err(e) => (Err(e), None),
            },
            "read" => match decode_read(&text) {
                Ok(r) => (Ok(()), Some(serde_json::to_value(&r).unwrap())),
                Err(e) => (Err(e), None),
            },
            other => panic!("{}: unknown shape {other}", row.file),
        };
        match (row.verdict.as_str(), verdict) {
            ("accept", Ok(())) => {
                let original: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(
                    numbers_as_f64(reserialised.unwrap()),
                    numbers_as_f64(strip_nulls(original)),
                    "{}: accepted but does not round-trip",
                    row.file
                );
                accepted += 1;
            }
            ("reject", Err(e)) => {
                let want = row
                    .rust_error
                    .as_deref()
                    .expect("reject row has rust_error");
                assert!(
                    e.contains(want),
                    "{}: refused for the wrong reason.\n  want substring: {want}\n  got: {e}",
                    row.file
                );
                rejected += 1;
            }
            ("accept", Err(e)) => panic!("{}: manifest says accept, Rust refused: {e}", row.file),
            ("reject", Ok(())) => panic!("{}: manifest says reject, Rust accepted", row.file),
            (other, _) => panic!("{}: unknown verdict {other}", row.file),
        }
    }
    println!("octad schema fixtures: {accepted} accepted and round-tripped, {rejected} refused as recorded");
}
