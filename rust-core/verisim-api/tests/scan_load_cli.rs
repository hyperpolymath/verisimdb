// SPDX-License-Identifier: MPL-2.0

//! The `verisim-load-scans` binary itself: what it sends, prints, writes
//! and exits with.  `scan_load_http.rs` covers the library it calls; this
//! file covers the argument handling and the runtime that `main` builds.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use verisim_api::{build_router, mount_with_prefix, ApiConfig, AppState};

const PANLL: &str = "7c88fa4f-896d-8d24-8389-196be4697013";

async fn start() -> String {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let config = ApiConfig::default();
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

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "verisim-scan-load-cli-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("scans")).expect("mkdir");
    std::fs::create_dir_all(dir.join("registry")).expect("mkdir");
    std::fs::write(
        dir.join("registry/repos.json"),
        format!(r#"[{{"name":"panll","uuid":"{PANLL}"}}]"#),
    )
    .expect("write registry");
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
    let server = start().await;
    let dir = temp_dir("load");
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

    let dir = temp_dir("noscans");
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
