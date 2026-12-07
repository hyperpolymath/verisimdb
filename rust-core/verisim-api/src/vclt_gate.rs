// SPDX-License-Identifier: MPL-2.0
// Copyright (c) Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>
//! VCL-total gate integration (consumer half) for the Rust VCL endpoint.
//!
//! The `vclt-gate` binary (vcl-ut) decides whether a statement is admissible
//! at its declared safety level. The contract
//! (vcl-ut `docs/vclt-gate-contract.adoc`) places it ahead of any statement
//! that mutates live state, and requires a consumer with a gate configured to
//! fail closed when the gate cannot render a verdict.
//!
//! | Gate outcome                         | [`Verdict`]   | Caller must      |
//! |--------------------------------------|---------------|------------------|
//! | exit 0                               | `Admit`       | proceed          |
//! | exit 1                               | `Reject`      | refuse, 422      |
//! | exit 2 / cannot start / timeout / other | `Unavailable` | refuse, 503   |
//!
//! Transport: one JSON request object on the child's stdin, read to EOF; one
//! JSON response object on stdout. No shell is involved: the gate path is the
//! executable and the statement travels only inside the JSON body.
//!
//! This mirrors `VeriSim.Query.VCLTGate` in the Elixir orchestration layer,
//! which uses the contract's `--input <file>` transport because the BEAM
//! cannot close a child's stdin.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::{debug, info, warn};

/// How long the gate may take before it counts as unavailable.
const GATE_TIMEOUT: Duration = Duration::from_secs(5);

/// The gate's decision on one statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Admissible. Carries the certified level when the gate reported one.
    Admit(Option<u8>),
    /// Inadmissible, with the gate's human-readable reasons (never empty).
    Reject(Vec<String>),
    /// No verdict was rendered. A configured gate that cannot decide must
    /// not be bypassed.
    Unavailable,
}

/// Put `statement` to the gate binary at `gate_path`.
///
/// The schema is omitted, so the gate uses the empty schema and
/// schema-dependent levels fail closed (contract §"Schema payload").
pub async fn certify(gate_path: &str, statement: &str) -> Verdict {
    certify_within(gate_path, statement, GATE_TIMEOUT).await
}

async fn certify_within(gate_path: &str, statement: &str, limit: Duration) -> Verdict {
    match tokio::time::timeout(limit, invoke(gate_path, statement)).await {
        Ok(verdict) => verdict,
        Err(_) => {
            // `kill_on_drop` kills the child when the future is dropped here.
            warn!(timeout = ?limit, "vclt-gate: timed out — failing closed");
            Verdict::Unavailable
        }
    }
}

async fn invoke(gate_path: &str, statement: &str) -> Verdict {
    let request = serde_json::json!({
        "schema_version": 1,
        "statement": statement,
    });

    let mut child = match Command::new(gate_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            warn!(error = %e, "vclt-gate: cannot start — failing closed");
            return Verdict::Unavailable;
        }
    };

    // Write the request and close stdin so the gate sees EOF. A gate that
    // exits without reading (EPIPE) is judged by its exit status below, so a
    // write error is not itself a verdict.
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(request.to_string().as_bytes()).await;
        let _ = stdin.shutdown().await;
    }

    let output = match child.wait_with_output().await {
        Ok(output) => output,
        Err(e) => {
            warn!(error = %e, "vclt-gate: cannot collect output — failing closed");
            return Verdict::Unavailable;
        }
    };

    let body: Option<serde_json::Value> = serde_json::from_slice(&output.stdout).ok();

    match output.status.code() {
        Some(0) => {
            let level = body
                .as_ref()
                .and_then(|b| b.get("certified_level"))
                .and_then(serde_json::Value::as_u64)
                .filter(|level| *level <= 10)
                .map(|level| level as u8);
            debug!(?level, "vclt-gate: admitted");
            Verdict::Admit(level)
        }
        Some(1) => {
            let reasons = reasons(body.as_ref());
            info!(reasons = %reasons.join("; "), "vclt-gate: rejected");
            Verdict::Reject(reasons)
        }
        code => {
            // Exit 2 (gate fault), any other status, or death by signal.
            warn!(?code, "vclt-gate: no verdict — failing closed");
            Verdict::Unavailable
        }
    }
}

/// The rejection reasons in a gate response: the contract's flat `reasons`
/// list, else the failing entries of `levels`, else a placeholder. Never
/// empty, so a rejection always says something.
fn reasons(body: Option<&serde_json::Value>) -> Vec<String> {
    let Some(body) = body else {
        return vec!["inadmissible (gate response unparseable)".to_string()];
    };

    let flat: Vec<String> = body
        .get("reasons")
        .and_then(serde_json::Value::as_array)
        .map(|rs| {
            rs.iter()
                .filter_map(|r| r.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if !flat.is_empty() {
        return flat;
    }

    let failed: Vec<String> = body
        .get("levels")
        .and_then(serde_json::Value::as_array)
        .map(|levels| {
            levels
                .iter()
                .filter(|l| l.get("status").and_then(serde_json::Value::as_str) == Some("fail"))
                .map(|l| {
                    format!(
                        "L{} {}: {}",
                        l.get("level")
                            .and_then(serde_json::Value::as_i64)
                            .unwrap_or(-1),
                        l.get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("?"),
                        l.get("reason")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("rejected"),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    if !failed.is_empty() {
        return failed;
    }

    vec!["inadmissible (no detail)".to_string()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_prefers_the_flat_list() {
        let body = serde_json::json!({
            "reasons": ["L4 InjectionProof: raw string literal"],
            "levels": [{"level": 1, "name": "SchemaBound", "status": "fail"}]
        });
        assert_eq!(
            reasons(Some(&body)),
            vec!["L4 InjectionProof: raw string literal"]
        );
    }

    #[test]
    fn reasons_falls_back_to_failing_levels() {
        let body = serde_json::json!({
            "levels": [
                {"level": 1, "name": "SchemaBound", "status": "pass"},
                {"level": 4, "name": "InjectionProof", "status": "fail", "reason": "raw literal"}
            ]
        });
        assert_eq!(reasons(Some(&body)), vec!["L4 InjectionProof: raw literal"]);
    }

    #[test]
    fn reasons_is_never_empty() {
        assert_eq!(reasons(None).len(), 1);
        assert_eq!(reasons(Some(&serde_json::json!({}))).len(), 1);
        assert_eq!(reasons(Some(&serde_json::json!({"reasons": []}))).len(), 1);
    }

    #[tokio::test]
    async fn a_gate_that_hangs_is_unavailable_not_admitted() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("verisim-vclt-gate-hang-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let gate = dir.join("gate");
        // Would admit, but only after far longer than the limit.
        std::fs::write(
            &gate,
            "#!/bin/sh\nsleep 30\necho '{\"certified_level\":10}'\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o755)).unwrap();

        let started = std::time::Instant::now();
        let verdict = certify_within(
            gate.to_str().unwrap(),
            "DELETE x",
            Duration::from_millis(200),
        )
        .await;

        assert_eq!(verdict, Verdict::Unavailable);
        assert!(started.elapsed() < Duration::from_secs(10));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An admitting gate (exit 0) that prints `stdout`.
    async fn admit_with(name: &str, stdout: &str) -> Verdict {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("verisim-vclt-gate-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let gate = dir.join("gate");
        std::fs::write(
            &gate,
            format!("#!/bin/sh\ncat >/dev/null\necho '{stdout}'\nexit 0\n"),
        )
        .unwrap();
        std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o755)).unwrap();

        let verdict = certify(gate.to_str().unwrap(), "DELETE x").await;
        let _ = std::fs::remove_dir_all(&dir);
        verdict
    }

    #[tokio::test]
    async fn the_certified_level_is_reported_only_within_the_ladder() {
        // The ladder is L0..L10. Both ends are levels; anything past the top
        // is not a level this code knows, so it admits with no level claimed.
        assert_eq!(
            admit_with("l0", r#"{"certified_level":0}"#).await,
            Verdict::Admit(Some(0))
        );
        assert_eq!(
            admit_with("l10", r#"{"certified_level":10}"#).await,
            Verdict::Admit(Some(10))
        );
        assert_eq!(
            admit_with("l11", r#"{"certified_level":11}"#).await,
            Verdict::Admit(None)
        );
        assert_eq!(
            admit_with("l300", r#"{"certified_level":300}"#).await,
            Verdict::Admit(None)
        );
        assert_eq!(
            admit_with("neg", r#"{"certified_level":-1}"#).await,
            Verdict::Admit(None)
        );
    }
}
