//! memory-nexus-mcp: a lightweight MCP server for multi-agent shared memory
//! and asynchronous task coordination.

#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;

use memory_nexus_mcp::server::AppState;
use memory_nexus_mcp::storage::{prepare_data_dir, Store, STATE_FILE};

#[derive(Debug, Parser)]
#[command(
    name = "memory-nexus-mcp",
    version,
    about = "Lightweight MCP server for multi-agent shared memory and task coordination"
)]
struct Cli {
    /// Address to listen on.
    #[arg(long, env = "MEMORY_NEXUS_BIND", default_value = "127.0.0.1:8787")]
    bind: String,

    /// Additional exact HTTP(S) origins allowed to call /mcp.
    #[arg(
        long = "allowed-origin",
        env = "MEMORY_NEXUS_ALLOWED_ORIGINS",
        value_delimiter = ','
    )]
    allowed_origins: Vec<String>,

    /// Directory used for persistent state and the Markdown summary.
    #[arg(long, env = "MEMORY_NEXUS_DATA_DIR", default_value = "./data")]
    data_dir: PathBuf,

    /// Validate configuration and data-directory permissions, then exit.
    #[arg(long)]
    dry_run: bool,
}

fn read_token() -> Option<String> {
    std::env::var("MEMORY_NEXUS_TOKEN")
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let token = read_token();

    let bind: SocketAddr = match cli.bind.parse() {
        Ok(addr) => addr,
        Err(e) => {
            eprintln!("error: invalid bind address '{}': {e}", cli.bind);
            std::process::exit(2);
        }
    };

    if token.is_none() && !bind.ip().is_loopback() {
        eprintln!(
            "error: refusing to bind non-loopback address {bind} without authentication; set MEMORY_NEXUS_TOKEN"
        );
        std::process::exit(2);
    }

    if cli.dry_run {
        if let Err(e) = prepare_data_dir(&cli.data_dir) {
            eprintln!(
                "dry-run failed: data directory {} is not usable: {e}",
                cli.data_dir.display()
            );
            std::process::exit(1);
        }
        let state_path = cli.data_dir.join(STATE_FILE);
        if state_path.exists() {
            if let Err(e) = Store::open(&cli.data_dir) {
                eprintln!("dry-run failed: {e}");
                std::process::exit(1);
            }
        }
        println!("dry-run ok");
        println!("  bind: {bind}");
        println!("  data_dir: {}", cli.data_dir.display());
        println!(
            "  auth: {}",
            if token.is_some() {
                "enabled (bearer token)"
            } else {
                "disabled (loopback only; set MEMORY_NEXUS_TOKEN for auth)"
            }
        );
        return;
    }

    let store = match Store::open(&cli.data_dir) {
        Ok(store) => Arc::new(store),
        Err(e) => {
            eprintln!(
                "error: cannot open data directory {}: {e}",
                cli.data_dir.display()
            );
            std::process::exit(1);
        }
    };

    if token.is_none() {
        eprintln!(
            "warning: MEMORY_NEXUS_TOKEN is not set; running on loopback without authentication"
        );
    }

    let state = AppState::new(store, token.as_deref()).with_allowed_origins(cli.allowed_origins);
    let listener = match tokio::net::TcpListener::bind(bind).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("error: cannot bind {bind}: {e}");
            std::process::exit(1);
        }
    };
    let bind = listener
        .local_addr()
        .expect("bound listener has a local address");
    eprintln!(
        "memory-nexus-mcp {} listening on http://{bind} (auth: {})",
        env!("CARGO_PKG_VERSION"),
        if state.auth_enabled() { "on" } else { "off" }
    );

    if let Err(e) = axum::serve(listener, memory_nexus_mcp::server::router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        eprintln!("server error: {e}");
        std::process::exit(1);
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
