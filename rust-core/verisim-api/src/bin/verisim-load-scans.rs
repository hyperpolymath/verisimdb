// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>

//! `verisim-load-scans`: load `verisimdb-data/scans/*.json` into a running
//! VeriSimDB server, one octad per repository, keyed by its chora id.
//!
//! ```text
//! verisim-load-scans --scans DIR --registry DIR [--deeds DIR]
//!                    [--server URL] [--source-prefix TEXT] [--report FILE]
//! ```
//!
//! * `--scans` the directory of `<repo>.json` scan files.
//! * `--registry` chora-registry's `worker/data` directory (`repos.json`,
//!   and `archive.json` when present).
//! * `--deeds` a directory of `<repo>_chora.deed` files, read only for a
//!   repository the registry has no row for (fill it with
//!   `scripts/scan-load/fetch-chora-deeds.sh`).
//! * `--server` the API base; default `http://127.0.0.1:8080/api/v1`.
//! * `--source-prefix` how provenance names the scans directory; default
//!   `verisimdb-data/scans`.
//! * `--report` write one JSON object per scan file (JSON Lines).
//!
//! It prints the mapped, unmapped, skipped and failed counts, and exits 1 if any
//! file failed to load.

use std::path::PathBuf;
use std::process::ExitCode;

use verisim_api::scan_load::{plan_scans, send_planned, LoadOptions, Registry};

fn usage() -> ExitCode {
    eprintln!(
        "usage: verisim-load-scans --scans DIR --registry DIR [--deeds DIR] \
         [--server URL] [--source-prefix TEXT] [--report FILE]"
    );
    ExitCode::from(2)
}

// File input happens before the runtime starts (`plan_scans`); the runtime
// only sends.
fn main() -> ExitCode {
    let mut scans = None;
    let mut registry_dir = None;
    let mut deeds = None;
    let mut server = "http://127.0.0.1:8080/api/v1".to_string();
    let mut source_prefix = "verisimdb-data/scans".to_string();
    let mut report_path = None;

    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let Some(value) = args.next() else {
            return usage();
        };
        match flag.as_str() {
            "--scans" => scans = Some(PathBuf::from(value)),
            "--registry" => registry_dir = Some(PathBuf::from(value)),
            "--deeds" => deeds = Some(PathBuf::from(value)),
            "--server" => server = value.trim_end_matches('/').to_string(),
            "--source-prefix" => source_prefix = value,
            "--report" => report_path = Some(PathBuf::from(value)),
            _ => return usage(),
        }
    }
    let (Some(scans), Some(registry_dir)) = (scans, registry_dir) else {
        return usage();
    };

    let repos = match std::fs::read_to_string(registry_dir.join("repos.json")) {
        Ok(text) => text,
        Err(e) => {
            eprintln!("{}: {e}", registry_dir.join("repos.json").display());
            return ExitCode::from(2);
        }
    };
    let archive = std::fs::read_to_string(registry_dir.join("archive.json")).ok();
    let registry = match Registry::from_json(&repos, archive.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };

    // reqwest is built without a default TLS provider; install one so an
    // https server URL works too.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let client = match reqwest::Client::builder().build() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("http client: {e}");
            return ExitCode::from(2);
        }
    };

    let opts = LoadOptions {
        server,
        scans,
        registry,
        deeds,
        source_prefix,
    };
    let planned = match plan_scans(&opts) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("tokio runtime: {e}");
            return ExitCode::from(2);
        }
    };
    let report = runtime.block_on(send_planned(&client, &opts.server, planned));
    drop(runtime);

    if let Some(path) = report_path {
        let mut text = String::new();
        for row in &report.rows {
            text.push_str(&row.to_json().to_string());
            text.push('\n');
        }
        if let Err(e) = std::fs::write(&path, text) {
            eprintln!("{}: {e}", path.display());
            return ExitCode::from(2);
        }
    }

    println!("registry rows: {}", opts.registry.len());
    println!("scan files:    {}", report.rows.len());
    println!("mapped:        {}", report.mapped());
    println!("unmapped:      {}", report.unmapped());
    println!(
        "skipped:       {} (same chora id as a loaded scan)",
        report.skipped()
    );
    println!("failed:        {}", report.failed());
    for (source, n) in report.count_by(|r| r.class.to_string()) {
        println!("  id source {source}: {n}");
    }
    for (status, n) in report.count_by(|r| r.status.to_string()) {
        println!("  status {status}: {n}");
    }
    for row in report
        .rows
        .iter()
        .filter(|r| r.status == "failed" || r.status == "skipped")
    {
        println!(
            "  {} {}: {}",
            row.status,
            row.label,
            row.error.as_deref().unwrap_or("")
        );
    }
    if report.failed() > 0 {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}
