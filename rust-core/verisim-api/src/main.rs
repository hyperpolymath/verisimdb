// SPDX-License-Identifier: MPL-2.0
//! VeriSimDB API server binary
//!
//! Starts the HTTP API server for VeriSimDB.
//! Defaults to IPv6-only ([::]). Set VERISIM_ENABLE_IPV4=true for dual-stack,
//! or VERISIM_HOST to choose the address. With VERISIM_HOST unset and no IPv6
//! on the host, it listens on 127.0.0.1 only and logs a warning.
//! Set VERISIM_TLS_CERT and VERISIM_TLS_KEY for HTTPS mode.

use verisim_api::ApiConfig;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Install aws-lc-rs as the default crypto provider (post-quantum key exchange)
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("failed to install aws-lc-rs crypto provider");

    // Initialize tracing with structured JSON output
    let json_logging = std::env::var("VERISIM_LOG_FORMAT")
        .map(|v| v == "json")
        .unwrap_or(true); // JSON by default in production

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    if json_logging {
        tracing_subscriber::fmt()
            .json()
            .with_env_filter(env_filter)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(env_filter).init();
    }

    // IPv6-only by default; VERISIM_ENABLE_IPV4=true for dual-stack (0.0.0.0)
    let default_host = if std::env::var("VERISIM_ENABLE_IPV4")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false)
    {
        "0.0.0.0".to_string()
    } else {
        "[::]".to_string()
    };

    let persist_dir = std::env::var("VERISIM_PERSISTENCE_DIR").ok();

    // VERISIM_HOST, when set, is used as given (a failure to bind it is an
    // error). Unset, the default above is used, unless it is the IPv6
    // wildcard and this host has no IPv6 (a kernel or container without
    // it refuses [::] with "address family not supported"): then the
    // server listens on 127.0.0.1 only and says so. Loopback, not 0.0.0.0,
    // because opening every IPv4 interface stays an explicit choice
    // (VERISIM_ENABLE_IPV4 or VERISIM_HOST).
    let host = match std::env::var("VERISIM_HOST") {
        Ok(host) => host,
        Err(_) if default_host == "[::]" && !ipv6_available() => {
            tracing::warn!(
                "IPv6 is not available on this host: listening on 127.0.0.1 only. \
                 Set VERISIM_HOST (for example 0.0.0.0) or VERISIM_ENABLE_IPV4=true \
                 to listen elsewhere."
            );
            "127.0.0.1".to_string()
        }
        Err(_) => default_host,
    };

    let config = ApiConfig {
        host,
        port: std::env::var("VERISIM_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8080),
        enable_cors: std::env::var("VERISIM_ENABLE_CORS")
            .map(|v| v != "false" && v != "0")
            .unwrap_or(true),
        version_prefix: std::env::var("VERISIM_API_PREFIX")
            .unwrap_or_else(|_| "/api/v1".to_string()),
        vector_dimension: std::env::var("VERISIM_VECTOR_DIM")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(384),
        persistence_dir: persist_dir.clone(),
        grpc_port: std::env::var("VERISIM_GRPC_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(50051),
        max_body_size: std::env::var("VERISIM_MAX_BODY_SIZE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10 * 1024 * 1024),
        request_timeout_secs: std::env::var("VERISIM_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(30),
        max_connections: std::env::var("VERISIM_MAX_CONNECTIONS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1024),
        vclt_gate: std::env::var("VERISIM_VCLT_GATE")
            .ok()
            .filter(|path| !path.is_empty()),
    };

    let storage_mode = if cfg!(feature = "persistent") {
        "persistent"
    } else {
        "in-memory"
    };

    tracing::info!(
        host = %config.host,
        port = %config.port,
        storage = %storage_mode,
        persistence_dir = ?persist_dir,
        "Starting VeriSimDB API server"
    );

    // Check for TLS configuration
    let tls_cert = std::env::var("VERISIM_TLS_CERT").ok();
    let tls_key = std::env::var("VERISIM_TLS_KEY").ok();

    match (tls_cert, tls_key) {
        (Some(cert_path), Some(key_path)) => {
            tracing::info!(cert = %cert_path, "Starting with TLS enabled");
            verisim_api::serve_tls(config, &cert_path, &key_path).await?;
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err("Both VERISIM_TLS_CERT and VERISIM_TLS_KEY must be set for TLS".into());
        }
        (None, None) => {
            verisim_api::serve(config).await?;
        }
    }

    Ok(())
}

/// Whether this host can open an IPv6 socket at all. Binding the IPv6
/// loopback on an ephemeral port is the probe; the socket is closed at once.
fn ipv6_available() -> bool {
    std::net::TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)).is_ok()
}
