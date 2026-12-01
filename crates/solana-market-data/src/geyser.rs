use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use futures_util::StreamExt;
use lq_core::event::FeedStatus;
use lq_types::{Exchange, TimestampMs};
use solana_pubkey::Pubkey;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_stream::wrappers::ReceiverStream;
use tonic::codec::ProstCodec;
use tonic::codegen::http::uri::PathAndQuery;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
use tracing::{debug, info, warn};

use crate::models::{NormalizedSolanaEvent, SolanaMarket};

/// Geyser gRPC client configuration
#[derive(Debug, Clone)]
pub struct GeyserConfig {
    pub endpoint: String,
    pub x_token: Option<String>,
    pub commitment: String,
    pub ping_interval_secs: u64,
}

impl Default for GeyserConfig {
    fn default() -> Self {
        Self {
            endpoint: "https://geyser.mainnet.solana.com".to_string(),
            x_token: None,
            commitment: "processed".to_string(),
            ping_interval_secs: 30,
        }
    }
}

/// Minimal subset of the Yellowstone Geyser protobuf schema.
///
/// Hand-written with `prost` so the crate builds without `protoc` or a
/// generated-code step. Field numbers follow `geyser.proto`; unknown fields
/// on the wire are ignored by prost, so newer server messages still decode.
mod proto {
    /// `geyser.SubscribeRequest` (only the fields this client needs).
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct SubscribeRequest {
        /// tag 1: map<string, SubscribeRequestFilterAccounts>
        #[prost(map = "string, message", tag = "1")]
        pub accounts: std::collections::HashMap<String, SubscribeRequestFilterAccounts>,
        /// tag 6: optional CommitmentLevel
        #[prost(enumeration = "CommitmentLevel", optional, tag = "6")]
        pub commitment: Option<i32>,
        /// tag 9: optional SubscribeRequestPing
        #[prost(message, optional, tag = "9")]
        pub ping: Option<SubscribeRequestPing>,
    }

    /// `geyser.SubscribeRequestFilterAccounts` (account list only).
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct SubscribeRequestFilterAccounts {
        /// tag 2: repeated string account
        #[prost(string, repeated, tag = "2")]
        pub account: Vec<String>,
    }

    /// `geyser.SubscribeRequestPing`
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct SubscribeRequestPing {
        #[prost(int32, tag = "1")]
        pub id: i32,
    }

    /// `geyser.CommitmentLevel`
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
    #[repr(i32)]
    pub enum CommitmentLevel {
        Processed = 0,
        Confirmed = 1,
        Finalized = 2,
    }

    /// `geyser.SubscribeUpdate` (account/ping/pong updates only).
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct SubscribeUpdate {
        #[prost(string, repeated, tag = "1")]
        pub filters: Vec<String>,
        #[prost(oneof = "subscribe_update::UpdateOneof", tags = "2, 6, 9")]
        pub update_oneof: Option<subscribe_update::UpdateOneof>,
    }

    pub mod subscribe_update {
        #[derive(Clone, PartialEq, prost::Oneof)]
        pub enum UpdateOneof {
            /// tag 2
            #[prost(message, tag = "2")]
            Account(super::SubscribeUpdateAccount),
            /// tag 6
            #[prost(message, tag = "6")]
            Ping(super::SubscribeUpdatePing),
            /// tag 9
            #[prost(message, tag = "9")]
            Pong(super::SubscribeUpdatePong),
        }
    }

    /// `geyser.SubscribeUpdateAccount`
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct SubscribeUpdateAccount {
        #[prost(message, optional, tag = "1")]
        pub account: Option<SubscribeUpdateAccountInfo>,
        #[prost(uint64, tag = "2")]
        pub slot: u64,
    }

    /// `geyser.SubscribeUpdateAccountInfo`
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct SubscribeUpdateAccountInfo {
        #[prost(bytes = "vec", tag = "1")]
        pub pubkey: Vec<u8>,
        #[prost(uint64, tag = "2")]
        pub lamports: u64,
        #[prost(bytes = "vec", tag = "3")]
        pub owner: Vec<u8>,
        #[prost(bool, tag = "4")]
        pub executable: bool,
        #[prost(uint64, tag = "5")]
        pub rent_epoch: u64,
        #[prost(bytes = "vec", tag = "6")]
        pub data: Vec<u8>,
        #[prost(uint64, tag = "7")]
        pub write_version: u64,
        #[prost(bytes = "vec", optional, tag = "8")]
        pub txn_signature: Option<Vec<u8>>,
    }

    /// `geyser.SubscribeUpdatePing`
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct SubscribeUpdatePing {}

    /// `geyser.SubscribeUpdatePong`
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct SubscribeUpdatePong {
        #[prost(int32, tag = "1")]
        pub id: i32,
    }
}

const GEYSER_SERVICE_PATH: &str = "/geyser.Geyser/Subscribe";
const ACCOUNTS_FILTER_NAME: &str = "aegis";

/// Geyser gRPC client for real-time account updates.
///
/// `connect` opens the bi-directional `Geyser.Subscribe` stream and spawns a
/// reader task that forwards account updates to [`GeyserAccountUpdate`]s,
/// answers server pings with client pings, and reports disconnects on the
/// internal status watch channel.
pub struct GeyserClient {
    config: GeyserConfig,
    accounts_tx: mpsc::UnboundedSender<GeyserAccountUpdate>,
    accounts_rx: Option<mpsc::UnboundedReceiver<GeyserAccountUpdate>>,
    subscribed_accounts: Vec<Pubkey>,
    request_tx: Option<mpsc::Sender<proto::SubscribeRequest>>,
    status_rx: watch::Receiver<bool>,
    task: Option<JoinHandle<()>>,
}

#[derive(Debug, Clone)]
pub struct GeyserAccountUpdate {
    pub slot: u64,
    pub signature: String,
    pub account: Pubkey,
    pub data: Vec<u8>,
    pub owner: Pubkey,
    pub executable: bool,
    pub rent_epoch: u64,
    pub lamports: u64,
}

impl GeyserClient {
    pub fn new(config: GeyserConfig) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (_, status_rx) = watch::channel(false);
        Self {
            config,
            accounts_tx: tx,
            accounts_rx: Some(rx),
            subscribed_accounts: Vec::new(),
            request_tx: None,
            status_rx,
            task: None,
        }
    }

    /// Open the gRPC stream. Any previous subscription task is stopped first.
    pub async fn connect(&mut self) -> Result<()> {
        if self.config.endpoint.trim().is_empty() {
            bail!("Empty Geyser endpoint");
        }
        let commitment = parse_commitment(&self.config.commitment)?;

        self.stop();

        let channel = connect_channel(&self.config).await?;
        let (request_tx, request_rx) = mpsc::channel(64);

        // The initial request carries the current account filters so a
        // reconnect resumes the previous subscription without a gap.
        let initial = Self::subscription_request(&self.subscribed_accounts, commitment);
        request_tx
            .send(initial)
            .await
            .map_err(|_| anyhow!("Geyser request channel closed during connect"))?;

        let mut grpc = tonic::client::Grpc::new(channel);
        grpc.ready()
            .await
            .map_err(|e| anyhow!("Geyser service not ready: {e}"))?;

        let mut request = tonic::Request::new(ReceiverStream::new(request_rx));
        if let Some(token) = &self.config.x_token {
            let value = tonic::metadata::MetadataValue::try_from(token.as_str())
                .map_err(|e| anyhow!("Invalid Geyser x-token: {e}"))?;
            request.metadata_mut().insert("x-token", value);
        }

        let codec: ProstCodec<proto::SubscribeRequest, proto::SubscribeUpdate> =
            ProstCodec::default();
        let response = grpc
            .streaming(
                request,
                PathAndQuery::from_static(GEYSER_SERVICE_PATH),
                codec,
            )
            .await
            .map_err(|status| anyhow!("Geyser subscribe failed: {status}"))?;

        let (status_tx, status_rx) = watch::channel(true);
        self.status_rx = status_rx;
        self.request_tx = Some(request_tx.clone());
        self.task = Some(tokio::spawn(run_subscription(
            response.into_inner(),
            request_tx,
            self.accounts_tx.clone(),
            status_tx,
            Duration::from_secs(self.config.ping_interval_secs.max(1)),
        )));

        info!(
            endpoint = %self.config.endpoint,
            accounts = self.subscribed_accounts.len(),
            commitment = %self.config.commitment,
            "Geyser subscription established"
        );
        Ok(())
    }

    /// Replace the set of accounts the stream watches. When already connected
    /// the updated filter is pushed over the live stream.
    pub async fn subscribe_accounts(&mut self, accounts: Vec<Pubkey>) -> Result<()> {
        self.subscribed_accounts = accounts;

        if let Some(tx) = &self.request_tx {
            let commitment = parse_commitment(&self.config.commitment)?;
            let request = Self::subscription_request(&self.subscribed_accounts, commitment);
            tx.send(request)
                .await
                .map_err(|_| anyhow!("Geyser request channel closed during resubscribe"))?;
        }

        info!(
            count = self.subscribed_accounts.len(),
            "Updated Geyser account subscription"
        );
        Ok(())
    }

    pub fn take_receiver(&mut self) -> Option<mpsc::UnboundedReceiver<GeyserAccountUpdate>> {
        self.accounts_rx.take()
    }

    pub fn sender(&self) -> mpsc::UnboundedSender<GeyserAccountUpdate> {
        self.accounts_tx.clone()
    }

    /// True while the gRPC subscription is live.
    pub fn is_connected(&self) -> bool {
        *self.status_rx.borrow()
    }

    fn subscription_request(
        accounts: &[Pubkey],
        commitment: proto::CommitmentLevel,
    ) -> proto::SubscribeRequest {
        let mut filters = HashMap::new();
        if !accounts.is_empty() {
            filters.insert(
                ACCOUNTS_FILTER_NAME.to_string(),
                proto::SubscribeRequestFilterAccounts {
                    account: accounts.iter().map(ToString::to_string).collect(),
                },
            );
        }
        proto::SubscribeRequest {
            accounts: filters,
            commitment: Some(commitment as i32),
            ping: None,
        }
    }

    fn stop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.request_tx = None;
    }
}

impl Drop for GeyserClient {
    fn drop(&mut self) {
        self.stop();
    }
}

fn parse_commitment(value: &str) -> Result<proto::CommitmentLevel> {
    match value.trim().to_ascii_lowercase().as_str() {
        "processed" => Ok(proto::CommitmentLevel::Processed),
        "confirmed" => Ok(proto::CommitmentLevel::Confirmed),
        "finalized" => Ok(proto::CommitmentLevel::Finalized),
        other => bail!(
            "Unsupported Geyser commitment '{other}' (expected processed, confirmed, or finalized)"
        ),
    }
}

async fn connect_channel(config: &GeyserConfig) -> Result<Channel> {
    let mut endpoint = Endpoint::from_shared(config.endpoint.clone())
        .map_err(|e| anyhow!("Invalid Geyser endpoint '{}': {e}", config.endpoint))?
        .connect_timeout(Duration::from_secs(10));

    if config.endpoint.starts_with("https://") {
        endpoint = endpoint
            .tls_config(ClientTlsConfig::new().with_webpki_roots())
            .context("failed to configure Geyser TLS")?;
    }

    endpoint
        .tcp_nodelay(true)
        .connect()
        .await
        .map_err(|e| anyhow!("Failed to connect to Geyser at '{}': {e}", config.endpoint))
}

/// Reader task: pump account updates, keep the stream alive with pings, and
/// flip the status watch to `false` when the stream ends.
async fn run_subscription(
    mut stream: tonic::codec::Streaming<proto::SubscribeUpdate>,
    request_tx: mpsc::Sender<proto::SubscribeRequest>,
    accounts_tx: mpsc::UnboundedSender<GeyserAccountUpdate>,
    status_tx: watch::Sender<bool>,
    ping_interval: Duration,
) {
    let mut ping_timer = tokio::time::interval(ping_interval);
    ping_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first tick completes immediately; consume it.
    ping_timer.tick().await;
    let mut ping_id: i32 = 0;

    loop {
        tokio::select! {
            update = stream.next() => {
                match update {
                    Some(Ok(update)) => {
                        if let Some(account) = account_update(&update) {
                            if accounts_tx.send(account).is_err() {
                                debug!("Geyser account receiver dropped; closing subscription");
                                break;
                            }
                        }
                    }
                    Some(Err(status)) => {
                        warn!(
                            code = ?status.code(),
                            error = %status.message(),
                            "Geyser stream error"
                        );
                        break;
                    }
                    None => {
                        info!("Geyser stream ended");
                        break;
                    }
                }
            }
            _ = ping_timer.tick() => {
                ping_id = ping_id.wrapping_add(1);
                let ping = proto::SubscribeRequest {
                    accounts: HashMap::new(),
                    commitment: None,
                    ping: Some(proto::SubscribeRequestPing { id: ping_id }),
                };
                if request_tx.send(ping).await.is_err() {
                    break;
                }
            }
        }
    }

    let _ = status_tx.send(false);
}

fn account_update(update: &proto::SubscribeUpdate) -> Option<GeyserAccountUpdate> {
    let proto::subscribe_update::UpdateOneof::Account(account) = update.update_oneof.as_ref()?
    else {
        return None;
    };
    let info = account.account.as_ref()?;
    let account_key = Pubkey::try_from(info.pubkey.as_slice()).ok()?;
    let owner = Pubkey::try_from(info.owner.as_slice()).ok()?;
    let signature = info
        .txn_signature
        .as_deref()
        .map(|sig| bs58::encode(sig).into_string())
        .unwrap_or_default();

    Some(GeyserAccountUpdate {
        slot: account.slot,
        signature,
        account: account_key,
        data: info.data.clone(),
        owner,
        executable: info.executable,
        rent_epoch: info.rent_epoch,
        lamports: info.lamports,
    })
}

/// A Geyser-based event source for a specific market
pub struct GeyserEventSource {
    client: GeyserClient,
    decoder: crate::decoder::SolanaEventDecoder,
    market: SolanaMarket,
    receiver: Option<mpsc::UnboundedReceiver<GeyserAccountUpdate>>,
}

impl GeyserEventSource {
    pub async fn new(config: GeyserConfig, market: SolanaMarket) -> Result<Self> {
        let mut client = GeyserClient::new(config);

        let pool_pubkey: Pubkey = market
            .pool_address
            .parse()
            .with_context(|| format!("Invalid Solana pool address '{}'", market.pool_address))?;
        // Set the filter before connecting so the very first request already
        // carries it (and reconnects inherit it).
        client.subscribe_accounts(vec![pool_pubkey]).await?;
        client.connect().await?;

        let receiver = client.take_receiver();
        let decoder = crate::decoder::SolanaEventDecoder::new(market.clone());

        Ok(Self {
            client,
            decoder,
            market,
            receiver,
        })
    }
}

#[async_trait]
impl crate::SolanaEventSource for GeyserEventSource {
    async fn connect(&mut self) -> Result<()> {
        // `GeyserClient::connect` re-uses `subscribed_accounts`, so the
        // subscription is restored without re-parsing the pool address or
        // replacing the update receiver.
        self.client.connect().await
    }

    async fn next_event(&mut self) -> Result<NormalizedSolanaEvent> {
        let mut rx = self
            .receiver
            .take()
            .ok_or_else(|| anyhow!("Geyser receiver not initialized"))?;
        let mut status = self.client.status_rx.clone();

        loop {
            tokio::select! {
                maybe = rx.recv() => {
                    match maybe {
                        Some(update) => {
                            if let Some(event) = self.decoder.decode_account_update(
                                update.slot,
                                &update.signature,
                                &update.data,
                                &update.owner,
                            )? {
                                self.receiver = Some(rx);
                                return Ok(event);
                            }
                        }
                        None => {
                            self.receiver = Some(rx);
                            return Err(anyhow!("Geyser update channel closed"));
                        }
                    }
                }
                changed = status.changed() => {
                    if changed.is_err() || !*status.borrow() {
                        self.receiver = Some(rx);
                        return Err(anyhow!("Geyser connection closed"));
                    }
                }
            }
        }
    }

    fn status(&self) -> FeedStatus {
        if self.client.is_connected() {
            FeedStatus::Healthy
        } else {
            FeedStatus::Disconnected
        }
    }

    fn market(&self) -> SolanaMarket {
        self.market.clone()
    }

    fn reconnect_base_ms(&self) -> u64 {
        self.client.config.ping_interval_secs * 1000
    }
}

/// Run a Geyser feed with reconnection logic
pub async fn run_geyser_feed<S: crate::SolanaEventSource>(
    mut source: S,
    bus: Arc<lq_core::bus::EventBus>,
) -> Result<()> {
    let market = source.market();
    let venue: Exchange = market.venue;
    let symbol = market.symbol.clone();

    loop {
        if let Err(e) = source.connect().await {
            tracing::error!(error = %e, "Geyser connect failed");
            tokio::time::sleep(tokio::time::Duration::from_millis(
                source.reconnect_base_ms(),
            ))
            .await;
            continue;
        }

        let _ = bus
            .market()
            .try_publish(lq_core::event::MarketEvent::Status {
                venue,
                symbol: symbol.clone(),
                status: FeedStatus::Healthy,
                ts: TimestampMs::now(),
            });

        while let Ok(event) = source.next_event().await {
            let normalized = event.to_market_event(venue);
            let _ = bus.market().try_publish(normalized);
        }

        warn!("Geyser disconnected, reconnecting...");
        let _ = bus
            .market()
            .try_publish(lq_core::event::MarketEvent::Status {
                venue,
                symbol: symbol.clone(),
                status: FeedStatus::Disconnected,
                ts: TimestampMs::now(),
            });

        tokio::time::sleep(tokio::time::Duration::from_millis(
            source.reconnect_base_ms(),
        ))
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    fn test_pubkey(seed: u8) -> Pubkey {
        Pubkey::new_from_array([seed; 32])
    }

    #[test]
    fn parses_supported_commitment_levels() {
        assert_eq!(
            parse_commitment("processed").unwrap(),
            proto::CommitmentLevel::Processed
        );
        assert_eq!(
            parse_commitment("CONFIRMED").unwrap(),
            proto::CommitmentLevel::Confirmed
        );
        assert_eq!(
            parse_commitment("finalized").unwrap(),
            proto::CommitmentLevel::Finalized
        );
        assert!(parse_commitment("recent").is_err());
    }

    #[test]
    fn subscription_request_roundtrips_with_expected_tags() {
        let key = test_pubkey(7);
        let request = GeyserClient::subscription_request(&[key], proto::CommitmentLevel::Confirmed);
        let bytes = request.encode_to_vec();
        let decoded = proto::SubscribeRequest::decode(bytes.as_slice()).unwrap();

        assert_eq!(
            decoded.accounts[ACCOUNTS_FILTER_NAME].account,
            vec![key.to_string()]
        );
        assert_eq!(decoded.commitment, Some(1));
        assert!(decoded.ping.is_none());
    }

    #[test]
    fn account_update_maps_wire_fields() {
        let key = test_pubkey(1);
        let owner = test_pubkey(2);
        let signature = [9u8; 64];

        let update = proto::SubscribeUpdate {
            filters: vec![ACCOUNTS_FILTER_NAME.to_string()],
            update_oneof: Some(proto::subscribe_update::UpdateOneof::Account(
                proto::SubscribeUpdateAccount {
                    slot: 42,
                    account: Some(proto::SubscribeUpdateAccountInfo {
                        pubkey: key.to_bytes().to_vec(),
                        lamports: 1_000,
                        owner: owner.to_bytes().to_vec(),
                        executable: false,
                        rent_epoch: 3,
                        data: vec![1, 2, 3],
                        write_version: 9,
                        txn_signature: Some(signature.to_vec()),
                    }),
                },
            )),
        };

        let mapped = account_update(&update).expect("account update");
        assert_eq!(mapped.slot, 42);
        assert_eq!(mapped.account, key);
        assert_eq!(mapped.owner, owner);
        assert_eq!(mapped.data, vec![1, 2, 3]);
        assert_eq!(mapped.lamports, 1_000);
        assert_eq!(mapped.rent_epoch, 3);
        assert!(!mapped.executable);
        assert_eq!(mapped.signature, bs58::encode(signature).into_string());
    }

    #[test]
    fn non_account_updates_are_ignored() {
        let update = proto::SubscribeUpdate {
            filters: vec![],
            update_oneof: Some(proto::subscribe_update::UpdateOneof::Ping(
                proto::SubscribeUpdatePing {},
            )),
        };
        assert!(account_update(&update).is_none());
    }

    #[tokio::test]
    async fn connect_rejects_empty_endpoint() {
        let mut client = GeyserClient::new(GeyserConfig {
            endpoint: String::new(),
            ..GeyserConfig::default()
        });
        assert!(client.connect().await.is_err());
    }

    #[tokio::test]
    async fn connect_rejects_invalid_endpoint() {
        let mut client = GeyserClient::new(GeyserConfig {
            endpoint: "not a valid endpoint".to_string(),
            ..GeyserConfig::default()
        });
        assert!(client.connect().await.is_err());
    }
}
