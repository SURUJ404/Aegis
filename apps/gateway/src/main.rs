//! Paper-only signed-order Gateway process.
//!
//! Wires the `lq-gateway` ingress to a durable `lq-sequencer` + `lq-perps`
//! state machine. No venue adapter and no live-trading switch exist here:
//! accepted commands are written to the WAL and applied to the deterministic
//! state machine only.
//!
//! Configuration (environment only; never put secrets in files):
//!
//! | Variable | Meaning |
//! |---|---|
//! | `AEGIS_GATEWAY_BIND` | listen address (default `127.0.0.1:8090`) |
//! | `AEGIS_GATEWAY_DATA_DIR` | sequencer WAL/snapshot directory (default `data/gateway`) |
//! | `AEGIS_GATEWAY_OPERATOR_TOKEN` | operator bearer for `/control/*` (unset = control disabled) |
//! | `AEGIS_GATEWAY_CLIENTS` | comma-separated `client_id=hex_public_key` pairs |
//! | `AEGIS_GATEWAY_RATE_LIMIT` | admitted commands per second per client (default 100) |
//!
//! The operator token and client Ed25519 keys are independent credentials.

use std::net::SocketAddr;

use anyhow::{bail, Context};
use lq_gateway::{GatewayConfig, OrderGateway, RateLimitConfig};
use lq_perps::PerpsState;
use lq_sequencer::{EventSink, Sequencer, SequencerConfig};

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

fn parse_clients(raw: &str) -> anyhow::Result<lq_gateway::KeyRegistry> {
    let mut registry = lq_gateway::KeyRegistry::new();
    for pair in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (client_id, public_key_hex) = pair
            .split_once('=')
            .with_context(|| format!("AEGIS_GATEWAY_CLIENTS entry is not id=hex: {pair}"))?;
        if !registry.register_hex(client_id.trim(), public_key_hex.trim()) {
            bail!("invalid Ed25519 public key for client {}", client_id.trim());
        }
    }
    Ok(registry)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let bind: SocketAddr = env_or("AEGIS_GATEWAY_BIND", "127.0.0.1:8090")
        .parse()
        .context("AEGIS_GATEWAY_BIND must be host:port")?;
    let data_dir = env_or("AEGIS_GATEWAY_DATA_DIR", "data/gateway");
    let clients_raw = std::env::var("AEGIS_GATEWAY_CLIENTS").unwrap_or_default();
    let registry = parse_clients(&clients_raw)?;
    let operator_token = std::env::var("AEGIS_GATEWAY_OPERATOR_TOKEN")
        .ok()
        .filter(|t| !t.is_empty());
    let max_requests = std::env::var("AEGIS_GATEWAY_RATE_LIMIT")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(100);

    let config = GatewayConfig {
        rate_limit: RateLimitConfig {
            max_requests,
            window_ms: 1_000,
        },
        ..Default::default()
    };
    let gateway = OrderGateway::with_registry(config, registry);
    let sequencer = Sequencer::open(SequencerConfig::new(&data_dir), PerpsState::new())
        .context("open sequencer")?;

    let router = {
        let sink: Option<std::sync::Arc<dyn EventSink>> = match lq_indexer::KafkaConfig::from_env()
        {
            Some(cfg) => {
                let publisher = lq_indexer::start_publisher(cfg)
                    .await
                    .context("start kafka index-event publisher")?;
                tracing::info!("publishing index events to kafka");
                Some(publisher)
            }
            None => {
                tracing::warn!("AEGIS_KAFKA_BROKERS not set; index events are not published");
                None
            }
        };
        lq_gateway::build_router_with_sink(sequencer, gateway, operator_token.clone(), sink)
    };
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(
        %bind,
        %data_dir,
        clients = clients_raw.matches('=').count(),
        operator_control = operator_token.is_some(),
        "paper-only signed-order gateway listening"
    );

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
