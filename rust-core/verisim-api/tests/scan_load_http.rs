// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>

//! The scan loader against a real server: scans in a temporary directory
//! are loaded over HTTP, then read back with `GET /api/v1/octads/{id}`.
//! The `verisim-load-scans` binary is run against the same server.
//!
//! The scans and the registry here are small stand-ins written by the
//! test.  The run over the real `verisimdb-data/scans` is recorded in the
//! PR and in `docs/octad-schema.adoc`, because that data lives in another
//! repository.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use verisim_api::scan_load::{plan_scans, send_planned, LoadOptions, Registry};
use verisim_api::schema::decode_read;
use verisim_api::{build_router, mount_with_prefix, ApiConfig, AppState};

const PANLL: &str = "7c88fa4f-896d-8d24-8389-196be4697013";
const SOLO: &str = "0b6f8a52-3c1e-8d2a-9f60-1a2b3c4d5e6f";

async fn start(data: &Path) -> String {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let config = ApiConfig {
        persistence_dir: Some(data.to_string_lossy().into_owned()),
        ..Default::default()
    };
    let prefix = config.version_prefix.clone();
    let state = AppState::new_async(config).await.expect("state");
    let app = mount_with_prefix(build_router(state), &prefix);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    format!("http://{addr}{prefix}")
}

fn write(dir: &Path, name: &str, text: &str) {
    std::fs::write(dir.join(name), text).expect("write fixture");
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "verisim-scan-load-http-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("scans")).expect("mkdir");
    std::fs::create_dir_all(dir.join("deeds")).expect("mkdir");
    dir
}

#[tokio::test]
async fn scans_load_keyed_by_chora_id_and_read_back() {
    let dir = temp_dir("main");
    let server = start(&dir.join("data")).await;
    let scans = dir.join("scans");
    let deeds = dir.join("deeds");
    let panll = json!({
        "language": "affinescript",
        "schema_version": "2.6",
        "weak_points": [
            {"category": "InsecureProtocol", "severity": "Medium", "location": "a.yml"},
            {"category": "PanicPath", "severity": "Critical", "location": "b.rs"},
            {"category": "PanicPath", "severity": "Critical", "location": "c.rs"}
        ]
    });
    write(&scans, "panll.json", &panll.to_string());
    // The same repository under an earlier name: not loaded over panll.
    write(&scans, "panll-old.json", r#"{"weak_points":[]}"#);
    write(&scans, "solo.json", r#"{"weak_points":null}"#);
    write(&scans, "nowhere.json", r#"{"weak_points":[]}"#);
    write(&scans, "u8only.json", r#"{"weak_points":[]}"#);
    write(&scans, "broken.json", "[1,2");
    std::fs::create_dir_all(scans.join("octads")).expect("mkdir");
    write(
        &deeds,
        "solo_chora.deed",
        &format!("(deed :repo-uuid #uuid\"{SOLO}\")"),
    );
    write(
        &deeds,
        "u8only_chora.deed",
        "(deed :repo-uuid #u8\"chora-registry:github.com/hyperpolymath/u8only\")",
    );
    let registry = Registry::from_json(
        &format!(r#"[{{"name":"panll","uuid":"{PANLL}"}}]"#),
        Some(&format!(
            r#"[{{"name":"panll","uuid":"{PANLL}","former":[{{"github":"hyperpolymath/panll-old"}}]}}]"#
        )),
    )
    .expect("registry");
    let opts = LoadOptions {
        server: server.clone(),
        scans: scans.clone(),
        registry,
        deeds: Some(deeds),
        source_prefix: "verisimdb-data@test/scans".to_string(),
    };
    let client = reqwest::Client::builder().build().expect("client");

    let planned = plan_scans(&opts).expect("plan");
    let report = send_planned(&client, &opts.server, planned).await;
    let by_label = |label: &str| {
        report
            .rows
            .iter()
            .find(|r| r.label == label)
            .unwrap_or_else(|| panic!("no row for {label}"))
            .clone()
    };
    assert_eq!(report.rows.len(), 6, "the octads/ directory is not a scan");
    assert_eq!(report.mapped(), 2, "panll and solo");
    assert_eq!(report.unmapped(), 2, "nowhere and u8only");
    assert_eq!(report.skipped(), 1, "panll-old");
    assert_eq!(report.failed(), 1, "broken");
    assert_eq!(by_label("panll").class, "registry");
    assert_eq!(by_label("solo").class, "repo-deed");
    assert_eq!(by_label("panll-old").status, "skipped");
    assert!(by_label("u8only").detail.contains("#u8"));

    // panll reads back under its chora id, with its counts and its label.
    let id = by_label("panll").octad_id.expect("panll id");
    assert_eq!(id, format!("repo-health-{PANLL}"));
    let text = client
        .get(format!("{server}/octads/{id}"))
        .send()
        .await
        .expect("get")
        .text()
        .await
        .expect("body");
    let read = decode_read(&text).expect("the served body is a schema read");
    let repo: Value = serde_json::to_value(read.repo.expect("repo")).expect("json");
    assert_eq!(
        repo,
        json!({"label": "panll", "chora": {"mapped": {"uuid": PANLL, "source": "chora-registry"}}})
    );
    let m = read.metadata.entries();
    assert_eq!(m["scan.weak_points"], "3");
    assert_eq!(m["scan.critical"], "2");
    assert_eq!(m["scan.medium"], "1");
    assert_eq!(m["scan.language"], "affinescript");
    assert_eq!(read.document.expect("document").title, "panll");
    assert_eq!(
        read.semantic.expect("semantic").types,
        vec!["verisim:RepoHealthScan".to_string()]
    );

    // An unmapped repository reads back as unmapped, not with a made-up id.
    let id = by_label("nowhere").octad_id.expect("nowhere id");
    let text = client
        .get(format!("{server}/octads/{id}"))
        .send()
        .await
        .expect("get")
        .text()
        .await
        .expect("body");
    let read = decode_read(&text).expect("read");
    let repo: Value = serde_json::to_value(read.repo.expect("repo")).expect("json");
    assert_eq!(repo, json!({"label": "nowhere", "chora": "unmapped"}));

    // A second load updates the same octads instead of adding more.
    let again = send_planned(&client, &opts.server, plan_scans(&opts).expect("plan")).await;
    assert_eq!(again.mapped(), 2);
    assert!(again
        .rows
        .iter()
        .filter(|r| r.status != "failed" && r.status != "skipped")
        .all(|r| r.status == "updated"));
    let _ = std::fs::remove_dir_all(&dir);
}

// The `verisim-load-scans` binary itself: what it sends, prints, writes and
// exits with, including the argument handling and the runtime `main` builds.

/// A temporary directory with `scans/` and a one-row `registry/`.
fn cli_dir(tag: &str) -> PathBuf {
    let dir = temp_dir(tag);
    std::fs::create_dir_all(dir.join("registry")).expect("mkdir");
    write(
        &dir.join("registry"),
        "repos.json",
        &format!(r#"[{{"name":"panll","uuid":"{PANLL}"}}]"#),
    );
    dir
}

fn loader(args: &[&std::ffi::OsStr]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_verisim-load-scans"))
        .args(args)
        // The server is on loopback; never route it through a proxy.
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .output()
        .expect("run verisim-load-scans")
}

/// Run the binary over `dir`, off the async workers so that the server in
/// this process keeps answering while the child runs.
async fn load(dir: &Path, server: &str) -> Output {
    let dir = dir.to_path_buf();
    let server = server.to_string();
    tokio::task::spawn_blocking(move || {
        loader(&[
            "--scans".as_ref(),
            dir.join("scans").as_os_str(),
            "--registry".as_ref(),
            dir.join("registry").as_os_str(),
            "--server".as_ref(),
            server.as_ref(),
            "--report".as_ref(),
            dir.join("report.jsonl").as_os_str(),
        ])
    })
    .await
    .expect("join")
}

#[tokio::test(flavor = "multi_thread")]
async fn binary_loads_reports_and_exits_by_outcome() {
    let dir = cli_dir("load");
    let server = start(&dir.join("data")).await;
    std::fs::write(dir.join("scans/panll.json"), r#"{"weak_points":[]}"#).expect("scan");

    let out = load(&dir, &server).await;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(stdout.contains("mapped:        1"), "{stdout}");
    assert!(stdout.contains("failed:        0"), "{stdout}");
    let report = std::fs::read_to_string(dir.join("report.jsonl")).expect("report");
    assert_eq!(report.lines().count(), 1, "{report}");
    assert!(report.contains(&format!("repo-health-{PANLL}")), "{report}");

    // The octad is really on the server, so the runtime did send.
    let client = reqwest::Client::builder().build().expect("client");
    let got = client
        .get(format!("{server}/octads/repo-health-{PANLL}"))
        .send()
        .await
        .expect("get");
    assert!(got.status().is_success(), "{}", got.status());

    // One file that cannot be loaded makes the whole run exit 1.
    std::fs::write(dir.join("scans/broken.json"), "[1,2").expect("scan");
    let out = load(&dir, &server).await;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stdout.contains("failed:        1"), "{stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn binary_exits_2_when_it_cannot_start() {
    let out = loader(&[]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).starts_with("usage: verisim-load-scans"),
        "{out:?}"
    );

    let dir = cli_dir("noscans");
    let out = loader(&[
        "--scans".as_ref(),
        dir.join("absent").as_os_str(),
        "--registry".as_ref(),
        dir.join("registry").as_os_str(),
    ]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("absent"),
        "{out:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
