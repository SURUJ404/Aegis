#[cfg(unix)]
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use futures_util::StreamExt;
#[cfg(unix)]
use tonic::transport::ClientTlsConfig;
#[cfg(unix)]
use yellowstone_grpc_client::{GeyserGrpcBuilder, GeyserGrpcClient};
#[cfg(unix)]
use yellowstone_grpc_proto::prelude::{
    subscribe_update::UpdateOneof, SubscribeRequest, SubscribeRequestFilterSlots,
    SubscribeRequestFilterTransactions,
};

#[cfg(any(unix, test))]
use crate::SolanaGeyserConfig;
#[cfg(unix)]
use crate::{now_ms, ObservedTransaction, SolanaMempool};

#[cfg(unix)]
pub async fn run_transaction_feed(config: SolanaGeyserConfig, mempool: SolanaMempool) {
    mempool.configure(&config);
    let mut backoff = Duration::from_secs(2);
    loop {
        mempool.set_feed_state(false, None);
        match connect_and_stream(&config, &mempool).await {
            Ok(()) => {
                mempool.set_feed_state(false, Some("Geyser stream ended".to_owned()));
                backoff = Duration::from_secs(2);
            }
            Err(error) => {
                let message = redact_error(format!("{error:#}"), &config);
                tracing::warn!(error = %message, "Solana transaction feed disconnected");
                mempool.set_feed_state(false, Some(message));
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

#[cfg(any(unix, test))]
fn redact_error(mut message: String, config: &SolanaGeyserConfig) -> String {
    message = message.replace(&config.endpoint, "[GEYSER_ENDPOINT]");
    if let Some(token) = config.token.as_deref() {
        message = message.replace(token, "[REDACTED]");
    }
    message
}

#[cfg(not(unix))]
pub async fn run_transaction_feed(
    config: crate::SolanaGeyserConfig,
    mempool: crate::SolanaMempool,
) {
    mempool.configure(&config);
    mempool.set_feed_state(
        false,
        Some("Yellowstone Geyser client is not supported on this platform".to_owned()),
    );
    std::future::pending::<()>().await;
}

#[cfg(unix)]
async fn connect_and_stream(
    config: &SolanaGeyserConfig,
    mempool: &SolanaMempool,
) -> anyhow::Result<()> {
    let builder = geyser_client_builder(config)?;
    let mut client = tokio::time::timeout(Duration::from_secs(10), builder.connect())
        .await
        .map_err(|_| anyhow::anyhow!("Geyser connection timed out"))??;
    let request = SubscribeRequest {
        transactions: HashMap::from([(
            "non_vote_transactions".to_owned(),
            SubscribeRequestFilterTransactions {
                vote: Some(false),
                account_include: config.program_filters.clone(),
                ..Default::default()
            },
        )]),
        slots: HashMap::from([(
            "processed_slots".to_owned(),
            SubscribeRequestFilterSlots {
                filter_by_commitment: Some(false),
                interslot_updates: Some(false),
            },
        )]),
        commitment: Some(0),
        ..Default::default()
    };
    let (_sink, mut stream) = tokio::time::timeout(
        Duration::from_secs(10),
        client.subscribe_with_request(Some(request)),
    )
    .await
    .map_err(|_| anyhow::anyhow!("Geyser subscription timed out"))??;
    mempool.set_feed_state(true, None);

    while let Some(update) = stream.next().await {
        let update = update?;
        match update.update_oneof {
            Some(UpdateOneof::Transaction(transaction_update)) => {
                let Some(info) = transaction_update.transaction else {
                    continue;
                };
                let signature = bs58::encode(&info.signature).into_string();
                let meta = info.meta;
                let message = info
                    .transaction
                    .as_ref()
                    .and_then(|transaction| transaction.message.as_ref());
                let mut account_keys = message
                    .map(|message| message.account_keys.clone())
                    .unwrap_or_default();
                if let Some(meta) = &meta {
                    account_keys.extend(meta.loaded_writable_addresses.iter().cloned());
                    account_keys.extend(meta.loaded_readonly_addresses.iter().cloned());
                }
                let mut seen_programs = HashSet::new();
                let program_ids = message
                    .map(|message| {
                        message
                            .instructions
                            .iter()
                            .filter_map(|instruction| {
                                account_keys.get(instruction.program_id_index as usize)
                            })
                            .map(|key| bs58::encode(key).into_string())
                            .filter(|program| seen_programs.insert(program.clone()))
                            .collect()
                    })
                    .unwrap_or_default();
                mempool.observe_transaction(ObservedTransaction {
                    signature,
                    slot: transaction_update.slot,
                    seen_at_ms: now_ms(),
                    execution_status: if meta.as_ref().is_some_and(|meta| meta.err.is_some()) {
                        "failed"
                    } else {
                        "processed"
                    },
                    fee_lamports: meta.as_ref().map(|meta| meta.fee),
                    account_count: account_keys.len(),
                    program_ids,
                });
            }
            Some(UpdateOneof::Slot(slot)) => mempool.observe_slot(slot.slot),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(unix)]
fn geyser_client_builder(config: &SolanaGeyserConfig) -> anyhow::Result<GeyserGrpcBuilder> {
    let builder = GeyserGrpcClient::build_from_shared(config.endpoint.clone())?
        .x_token(config.token.clone())?;
    if config.endpoint.starts_with("https://") {
        ensure_rustls_crypto_provider()?;
        Ok(builder.tls_config(ClientTlsConfig::new().with_native_roots())?)
    } else {
        Ok(builder)
    }
}

#[cfg(unix)]
fn ensure_rustls_crypto_provider() -> anyhow::Result<()> {
    if rustls::crypto::CryptoProvider::get_default().is_some() {
        return Ok(());
    }

    match rustls::crypto::ring::default_provider().install_default() {
        Ok(()) => Ok(()),
        Err(_) if rustls::crypto::CryptoProvider::get_default().is_some() => Ok(()),
        Err(_) => Err(anyhow::anyhow!(
            "failed to install the Rustls ring crypto provider"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_chain_is_preserved_and_credentials_are_redacted() {
        let config = SolanaGeyserConfig {
            endpoint: "https://geyser.example".to_owned(),
            token: Some("test-credential-value".to_owned()),
            program_filters: Vec::new(),
        };
        let error = anyhow::anyhow!(
            "connect to {} with token {}",
            config.endpoint,
            config.token.as_deref().unwrap()
        )
        .context("Geyser connection failed");

        let message = redact_error(format!("{error:#}"), &config);
        assert!(message.contains("Geyser connection failed"));
        assert!(!message.contains(&config.endpoint));
        assert!(!message.contains(config.token.as_deref().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn https_endpoint_builder_enables_tls() {
        let config = SolanaGeyserConfig {
            endpoint: "https://geyser.example".to_owned(),
            token: None,
            program_filters: Vec::new(),
        };
        assert!(geyser_client_builder(&config).is_ok());
    }
}
