// Copyright (c) Starcoin, Inc.
// SPDX-License-Identifier: Apache-2.0

#![allow(clippy::type_complexity)]

use crate::crypto::{BridgeAuthorityKeyPair, BridgeAuthoritySignInfo};
use crate::error::{BridgeError, BridgeResult};
use crate::eth_client::EthClient;
use crate::metrics::BridgeMetrics;
use crate::starcoin_bridge_client::{StarcoinClient, StarcoinClientInner};
use crate::types::{BridgeAction, SignedBridgeAction};
use async_trait::async_trait;
use axum::Json;
use ethers::providers::JsonRpcClient;
use ethers::types::TxHash;
use lru::LruCache;
use starcoin_bridge_types::base_types::TransactionDigest;
use starcoin_bridge_types::bridge::TOKEN_ID_USDT;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, Mutex, Semaphore};
use tracing::{error, info, warn};

const MAX_CONCURRENT_SIGN_REQUESTS: usize = 16;
const MAX_PENDING_SIGN_TASKS: usize = 1000;
const NEGATIVE_CACHE_CAPACITY: usize = 2048;
const DEFAULT_NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(30);

#[async_trait]
pub trait BridgeRequestHandlerTrait {
    // Handles a request to sign a BridgeAction that bridges assets
    // from Ethereum to Starcoin. The inputs are a transaction hash on Ethereum
    // that emitted the bridge event and the Event index in that transaction
    async fn handle_eth_tx_hash(
        &self,
        tx_hash_hex: String,
        event_idx: u16,
    ) -> Result<Json<SignedBridgeAction>, BridgeError>;
    // Handles a request to sign a BridgeAction that bridges assets
    // from Starcoin to Ethereum. The inputs are a transaction digest on Starcoin
    // that emitted the bridge event and the Event index in that transaction
    async fn handle_starcoin_bridge_tx_digest(
        &self,
        tx_digest_base58: String,
        event_idx: u16,
    ) -> Result<Json<SignedBridgeAction>, BridgeError>;
}

#[async_trait::async_trait]
pub trait ActionVerifier<K>: Send + Sync {
    // Name of the verifier, used for metrics
    fn name(&self) -> &'static str;
    async fn verify(&self, key: K) -> BridgeResult<BridgeAction>;
}

struct StarcoinActionVerifier<C> {
    starcoin_bridge_client: Arc<StarcoinClient<C>>,
}

struct EthActionVerifier<P> {
    eth_client: Arc<EthClient<P>>,
}

#[async_trait::async_trait]
impl<C> ActionVerifier<(TransactionDigest, u16)> for StarcoinActionVerifier<C>
where
    C: StarcoinClientInner + Send + Sync + 'static,
{
    fn name(&self) -> &'static str {
        "StarcoinActionVerifier"
    }

    async fn verify(&self, key: (TransactionDigest, u16)) -> BridgeResult<BridgeAction> {
        let (tx_digest, event_idx) = key;
        // Starcoin finality: 16 blocks * 3 seconds = ~48 seconds
        let finality_config = Some((16u64, 3u64));
        info!(
            "[StarcoinVerifier] Verifying Starcoin tx: digest={:?}, event_idx={}",
            tx_digest, event_idx
        );
        let result = self
            .starcoin_bridge_client
            .get_finalized_bridge_action_maybe(&tx_digest, event_idx, finality_config)
            .await;
        match &result {
            Ok(action) => {
                // Only USDT is supported
                if let Some(token_id) = action.token_id() {
                    if token_id != TOKEN_ID_USDT {
                        warn!(
                            "[StarcoinVerifier] ❌ Unsupported token_id={} (only USDT={} allowed): digest={:?}, event_idx={}",
                            token_id, TOKEN_ID_USDT, tx_digest, event_idx
                        );
                        return Err(BridgeError::UnsupportedTokenId(token_id));
                    }
                }
                info!(
                    "[StarcoinVerifier] ✅ Starcoin action verified: digest={:?}, event_idx={}, action={:?}",
                    tx_digest, event_idx, action
                );
            }
            Err(e) => {
                warn!(
                    "[StarcoinVerifier] ❌ Starcoin verification failed: digest={:?}, event_idx={}, error={:?}",
                    tx_digest, event_idx, e
                );
            }
        }
        result
    }
}

#[async_trait::async_trait]
impl<C> ActionVerifier<(TxHash, u16)> for EthActionVerifier<C>
where
    C: JsonRpcClient + Send + Sync + 'static,
{
    fn name(&self) -> &'static str {
        "EthActionVerifier"
    }

    async fn verify(&self, key: (TxHash, u16)) -> BridgeResult<BridgeAction> {
        let (tx_hash, event_idx) = key;
        info!(
            "[EthVerifier] Verifying ETH tx: hash={:?}, event_idx={}",
            tx_hash, event_idx
        );
        let result = self
            .eth_client
            .get_finalized_bridge_action_maybe(tx_hash, event_idx)
            .await;
        match &result {
            Ok(action) => {
                // Only USDT is supported
                if let Some(token_id) = action.token_id() {
                    if token_id != TOKEN_ID_USDT {
                        warn!(
                            "[EthVerifier] ❌ Unsupported token_id={} (only USDT={} allowed): hash={:?}, event_idx={}",
                            token_id, TOKEN_ID_USDT, tx_hash, event_idx
                        );
                        return Err(BridgeError::UnsupportedTokenId(token_id));
                    }
                }
                info!(
                    "[EthVerifier] ✅ ETH action verified: hash={:?}, event_idx={}, action={:?}",
                    tx_hash, event_idx, action
                );
            }
            Err(e) => {
                warn!(
                    "[EthVerifier] ❌ ETH verification failed: hash={:?}, event_idx={}, error={:?}",
                    tx_hash, event_idx, e
                );
            }
        }
        result
    }
}

trait NegativeCacheKey {
    type TxKey: std::hash::Hash + Eq + Clone + Send + Sync + 'static;
    fn tx_key(&self) -> Self::TxKey;
}

impl NegativeCacheKey for (TxHash, u16) {
    type TxKey = TxHash;
    fn tx_key(&self) -> Self::TxKey {
        self.0
    }
}

impl NegativeCacheKey for (TransactionDigest, u16) {
    type TxKey = TransactionDigest;
    fn tx_key(&self) -> Self::TxKey {
        self.0
    }
}

struct SignerWithCache<K: NegativeCacheKey> {
    signer: Arc<BridgeAuthorityKeyPair>,
    verifier: Arc<dyn ActionVerifier<K>>,
    /// Resolved results only (Ok or deterministic non-transient Err).
    /// Transient misses (e.g. TxNotFound) never insert into this cache,
    /// so uncached spam cannot evict valid signed actions.
    cache: Arc<Mutex<LruCache<K, BridgeResult<SignedBridgeAction>>>>,
    /// Per-key lock map for coalescing concurrent cache misses.
    in_flight: Arc<Mutex<HashMap<K, Arc<Mutex<()>>>>>,
    /// Short-TTL negative cache keyed by transaction identifier (ignoring event_idx)
    /// for TxNotFound and OriginTxFailed.
    negative_cache: Arc<Mutex<LruCache<K::TxKey, (BridgeError, Instant)>>>,
    negative_cache_ttl: Duration,
    concurrency_limit: Arc<Semaphore>,
    pending_limit: Arc<Semaphore>,
    metrics: Arc<BridgeMetrics>,
}

impl<K: NegativeCacheKey> Clone for SignerWithCache<K> {
    fn clone(&self) -> Self {
        Self {
            signer: self.signer.clone(),
            verifier: self.verifier.clone(),
            cache: self.cache.clone(),
            in_flight: self.in_flight.clone(),
            negative_cache: self.negative_cache.clone(),
            negative_cache_ttl: self.negative_cache_ttl,
            concurrency_limit: self.concurrency_limit.clone(),
            pending_limit: self.pending_limit.clone(),
            metrics: self.metrics.clone(),
        }
    }
}

impl<K> SignerWithCache<K>
where
    K: NegativeCacheKey + std::hash::Hash + Eq + Clone + Send + Sync + 'static,
{
    fn new(
        signer: Arc<BridgeAuthorityKeyPair>,
        verifier: impl ActionVerifier<K> + 'static,
        metrics: Arc<BridgeMetrics>,
    ) -> Self {
        Self {
            signer,
            verifier: Arc::new(verifier),
            cache: Arc::new(Mutex::new(LruCache::new(NonZeroUsize::new(1000).unwrap()))),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            negative_cache: Arc::new(Mutex::new(LruCache::new(
                NonZeroUsize::new(NEGATIVE_CACHE_CAPACITY).unwrap(),
            ))),
            negative_cache_ttl: DEFAULT_NEGATIVE_CACHE_TTL,
            concurrency_limit: Arc::new(Semaphore::new(MAX_CONCURRENT_SIGN_REQUESTS)),
            pending_limit: Arc::new(Semaphore::new(MAX_PENDING_SIGN_TASKS)),
            metrics,
        }
    }

    #[cfg(test)]
    fn with_negative_cache_ttl(mut self, ttl: Duration) -> Self {
        self.negative_cache_ttl = ttl;
        self
    }

    async fn try_fast_path(&self, key: &K) -> Option<BridgeResult<SignedBridgeAction>> {
        let verifier_name = self.verifier.name();
        if let Some(result) = self.cache.lock().await.get(key).cloned() {
            self.metrics
                .signer_with_cache_hit
                .with_label_values(&[verifier_name])
                .inc();
            info!(
                "[Signer] Cache hit for verifier={}, result={}",
                verifier_name,
                if result.is_ok() { "Ok" } else { "Err" }
            );
            return Some(result);
        }
        let tx_key = key.tx_key();
        let mut neg = self.negative_cache.lock().await;
        if let Some((err, cached_at)) = neg.get(&tx_key).cloned() {
            if cached_at.elapsed() < self.negative_cache_ttl {
                self.metrics
                    .signer_with_cache_hit
                    .with_label_values(&[verifier_name])
                    .inc();
                return Some(Err(err));
            }
            neg.pop(&tx_key);
        }
        None
    }

    fn spawn(
        self,
        mut rx: starcoin_metrics::metered_channel::Receiver<(
            K,
            oneshot::Sender<BridgeResult<SignedBridgeAction>>,
        )>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let (key, tx) = rx
                    .recv()
                    .await
                    .unwrap_or_else(|| panic!("Server signer's channel is closed"));
                if tx.is_closed() {
                    continue;
                }
                // Serve positive and negative cache hits immediately without acquiring
                // a verification permit or blocking behind slow uncached requests.
                if let Some(result) = self.try_fast_path(&key).await {
                    let _ = tx.send(result);
                    continue;
                }
                let pending_permit = match self.pending_limit.clone().try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => {
                        let _ = tx.send(Err(BridgeError::TransientProviderError(
                            "Signer overloaded".into(),
                        )));
                        continue;
                    }
                };
                let this = self.clone();
                tokio::spawn(async move {
                    let _pending_permit = pending_permit;
                    if tx.is_closed() {
                        return;
                    }
                    if let Some(result) = this.sign_with_cancel(key, || tx.is_closed()).await {
                        // The receiver may be dropped before the sender (client connection was dropped for example),
                        // we ignore the error in that case.
                        let _ = tx.send(result);
                    }
                });
            }
        })
    }

    #[cfg(test)]
    async fn sign(&self, key: K) -> BridgeResult<SignedBridgeAction> {
        self.sign_with_cancel(key, || false)
            .await
            .expect("non-cancellable sign must return a result")
    }

    async fn sign_with_cancel<F>(
        &self,
        key: K,
        is_cancelled: F,
    ) -> Option<BridgeResult<SignedBridgeAction>>
    where
        F: Fn() -> bool,
    {
        if is_cancelled() {
            return None;
        }
        if let Some(result) = self.try_fast_path(&key).await {
            return Some(result);
        }

        let flight_lock = {
            let mut map = self.in_flight.lock().await;
            map.entry(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _flight_guard = flight_lock.lock().await;

        // Re-check cancellation and caches after acquiring per-key lock in case
        // the caller disconnected or an in-flight request just populated them.
        let result = if is_cancelled() {
            None
        } else if let Some(cached) = self.try_fast_path(&key).await {
            Some(cached)
        } else {
            let _permit = self
                .concurrency_limit
                .clone()
                .acquire_owned()
                .await
                .expect("signing semaphore should not close");
            if is_cancelled() {
                None
            } else {
                Some(self.verify_and_cache(key.clone()).await)
            }
        };

        // Remove in-flight entry if no other waiter holds a reference to it
        // (strong_count == 2: one in map + one local `flight_lock`).
        {
            let mut map = self.in_flight.lock().await;
            if let Some(existing) = map.get(&key) {
                if Arc::ptr_eq(existing, &flight_lock) && Arc::strong_count(&flight_lock) == 2 {
                    map.remove(&key);
                }
            }
        }

        result
    }

    async fn verify_and_cache(&self, key: K) -> BridgeResult<SignedBridgeAction> {
        let signer = self.signer.clone();
        let verifier = self.verifier.clone();
        let verifier_name = verifier.name();
        let tx_key = key.tx_key();
        self.metrics
            .signer_with_cache_miss
            .with_label_values(&[verifier_name])
            .inc();
        info!(
            "[Signer] Cache miss for verifier={}, proceeding to verify",
            verifier_name
        );
        match verifier.verify(key.clone()).await {
            Ok(bridge_action) => {
                let sig = BridgeAuthoritySignInfo::new(&bridge_action, &signer);
                let result = SignedBridgeAction::new_from_data_and_sig(bridge_action.clone(), sig);
                info!(
                    "[Signer] ✅ Signed action successfully: verifier={}, action_chain_id={:?}, action_seq={}, action_type={}",
                    verifier_name,
                    bridge_action.chain_id(),
                    bridge_action.seq_number(),
                    std::any::type_name_of_val(&bridge_action)
                );
                self.cache.lock().await.put(key, Ok(result.clone()));
                self.negative_cache.lock().await.pop(&tx_key);
                Ok(result)
            }
            Err(e) => {
                let is_cached = matches!(
                    e,
                    BridgeError::BridgeEventInUnrecognizedStarcoinPackage
                        | BridgeError::BridgeEventInUnrecognizedEthContract
                        | BridgeError::BridgeEventNotActionable
                        | BridgeError::NoBridgeEventsInTxPosition
                        | BridgeError::UnsupportedTokenId(_)
                );
                if is_cached {
                    error!(
                        "[Signer] ❌ Non-transient error (will be cached): verifier={}, error={:?}",
                        verifier_name, e
                    );
                    self.cache.lock().await.put(key, Err(e.clone()));
                    self.negative_cache.lock().await.pop(&tx_key);
                } else {
                    if matches!(e, BridgeError::TxNotFound | BridgeError::OriginTxFailed) {
                        self.negative_cache
                            .lock()
                            .await
                            .put(tx_key, (e.clone(), Instant::now()));
                    }
                    warn!(
                        "[Signer] ⏳ Transient error (not cached, will retry): verifier={}, error={:?}",
                        verifier_name, e
                    );
                }
                Err(e)
            }
        }
    }

    #[cfg(test)]
    async fn get_testing_only(&self, key: K) -> Option<BridgeResult<SignedBridgeAction>> {
        self.cache.lock().await.get(&key).cloned()
    }
}

pub struct BridgeRequestHandler {
    starcoin_bridge_signer_tx: starcoin_metrics::metered_channel::Sender<(
        (TransactionDigest, u16),
        oneshot::Sender<BridgeResult<SignedBridgeAction>>,
    )>,
    eth_signer_tx: starcoin_metrics::metered_channel::Sender<(
        (TxHash, u16),
        oneshot::Sender<BridgeResult<SignedBridgeAction>>,
    )>,
}

impl BridgeRequestHandler {
    pub fn new<
        SC: StarcoinClientInner + Send + Sync + 'static,
        EP: JsonRpcClient + Send + Sync + 'static,
    >(
        signer: BridgeAuthorityKeyPair,
        starcoin_bridge_client: Arc<StarcoinClient<SC>>,
        eth_client: Arc<EthClient<EP>>,
        metrics: Arc<BridgeMetrics>,
    ) -> Self {
        let (starcoin_bridge_signer_tx, starcoin_bridge_rx) =
            starcoin_metrics::metered_channel::channel(
                1000,
                &starcoin_metrics::get_metrics()
                    .unwrap()
                    .channel_inflight
                    .with_label_values(&["server_starcoin_bridge_action_signing_queue"]),
            );
        let (eth_signer_tx, eth_rx) = starcoin_metrics::metered_channel::channel(
            1000,
            &starcoin_metrics::get_metrics()
                .unwrap()
                .channel_inflight
                .with_label_values(&["server_eth_action_signing_queue"]),
        );
        let signer = Arc::new(signer);

        SignerWithCache::new(
            signer.clone(),
            StarcoinActionVerifier {
                starcoin_bridge_client,
            },
            metrics.clone(),
        )
        .spawn(starcoin_bridge_rx);
        SignerWithCache::new(
            signer.clone(),
            EthActionVerifier { eth_client },
            metrics.clone(),
        )
        .spawn(eth_rx);

        Self {
            starcoin_bridge_signer_tx,
            eth_signer_tx,
        }
    }
}

#[async_trait]
impl BridgeRequestHandlerTrait for BridgeRequestHandler {
    async fn handle_eth_tx_hash(
        &self,
        tx_hash_hex: String,
        event_idx: u16,
    ) -> Result<Json<SignedBridgeAction>, BridgeError> {
        info!(
            "[Handler] 📥 Received ETH signature request: tx_hash={}, event_idx={}",
            tx_hash_hex, event_idx
        );
        let tx_hash = TxHash::from_str(&tx_hash_hex).map_err(|e| {
            error!(
                "[Handler] ❌ Invalid ETH tx_hash format: tx_hash={}, error={:?}",
                tx_hash_hex, e
            );
            BridgeError::InvalidTxHash
        })?;

        let (tx, rx) = oneshot::channel();
        self.eth_signer_tx
            .send(((tx_hash, event_idx), tx))
            .await
            .unwrap_or_else(|_| panic!("Server eth signing channel is closed"));
        let result = rx
            .await
            .unwrap_or_else(|_| panic!("Server signing task's oneshot channel is dropped"));
        match &result {
            Ok(signed_action) => {
                info!(
                    "[Handler] ✅ ETH signature request completed: tx_hash={}, event_idx={}, sig_pubkey={:?}",
                    tx_hash_hex, event_idx, signed_action.auth_sig().authority_pub_key_bytes()
                );
            }
            Err(e) => {
                warn!(
                    "[Handler] ❌ ETH signature request failed: tx_hash={}, event_idx={}, error={:?}",
                    tx_hash_hex, event_idx, e
                );
            }
        }
        Ok(Json(result?))
    }

    async fn handle_starcoin_bridge_tx_digest(
        &self,
        tx_digest_hex: String,
        event_idx: u16,
    ) -> Result<Json<SignedBridgeAction>, BridgeError> {
        info!(
            "[Handler] 📥 Received Starcoin signature request: tx_digest={}, event_idx={}",
            tx_digest_hex, event_idx
        );
        // Client sends hex-encoded tx_digest, decode it
        let tx_digest: TransactionDigest = hex::decode(tx_digest_hex.trim_start_matches("0x"))
            .ok()
            .and_then(|v| v.try_into().ok())
            .ok_or_else(|| {
                error!(
                    "[Handler] ❌ Invalid Starcoin tx_digest format: tx_digest={}",
                    tx_digest_hex
                );
                BridgeError::InvalidTxHash
            })?;
        let (tx, rx) = oneshot::channel();
        self.starcoin_bridge_signer_tx
            .send(((tx_digest, event_idx), tx))
            .await
            .unwrap_or_else(|_| panic!("Server starcoin signing channel is closed"));
        let result = rx
            .await
            .unwrap_or_else(|_| panic!("Server signing task's oneshot channel is dropped"));
        match &result {
            Ok(signed_action) => {
                info!(
                    "[Handler] ✅ Starcoin signature request completed: tx_digest={}, event_idx={}, sig_pubkey={:?}",
                    tx_digest_hex, event_idx, signed_action.auth_sig().authority_pub_key_bytes()
                );
            }
            Err(e) => {
                warn!(
                    "[Handler] ❌ Starcoin signature request failed: tx_digest={}, event_idx={}, error={:?}",
                    tx_digest_hex, event_idx, e
                );
            }
        }
        Ok(Json(result?))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::{
        eth_mock_provider::EthMockProvider,
        events::{init_all_struct_tags, MoveTokenDepositedEvent, StarcoinToEthTokenBridgeV1},
        starcoin_bridge_mock_client::StarcoinMockClient,
        test_utils::{
            get_test_log_and_action, get_test_starcoin_bridge_to_eth_bridge_action,
            mock_last_finalized_block, StarcoinAddressTestExt, TransactionDigestTestExt,
        },
    };
    use ethers::types::{Address as EthAddress, TransactionReceipt};
    use starcoin_bridge_json_rpc_types::StarcoinEvent;
    use starcoin_bridge_types::bridge::{BridgeChainId, TOKEN_ID_USDC, TOKEN_ID_USDT};
    use starcoin_bridge_types::{base_types::StarcoinAddress, crypto::get_key_pair};

    #[tokio::test]
    async fn test_starcoin_bridge_signer_with_cache() {
        let (_, kp): (_, BridgeAuthorityKeyPair) = get_key_pair();
        let signer = Arc::new(kp);
        let starcoin_bridge_client_mock = StarcoinMockClient::default();
        let starcoin_bridge_verifier = StarcoinActionVerifier {
            starcoin_bridge_client: Arc::new(StarcoinClient::new_for_testing(
                starcoin_bridge_client_mock.clone(),
            )),
        };
        let metrics = Arc::new(BridgeMetrics::new_for_testing());
        let starcoin_bridge_signer_with_cache =
            SignerWithCache::new(signer.clone(), starcoin_bridge_verifier, metrics);

        // Cache starts empty for unseen key
        let starcoin_bridge_tx_digest = TransactionDigest::random();
        let starcoin_bridge_event_idx = 42;
        assert!(starcoin_bridge_signer_with_cache
            .get_testing_only((starcoin_bridge_tx_digest, starcoin_bridge_event_idx))
            .await
            .is_none());

        // Test `sign` does NOT cache transient errors in positive cache
        let starcoin_bridge_tx_digest = TransactionDigest::random();
        let starcoin_bridge_event_idx = 0;

        // Mock an non-cacheable error such as rpc error
        starcoin_bridge_client_mock.add_events_by_tx_digest_error(starcoin_bridge_tx_digest);
        starcoin_bridge_signer_with_cache
            .sign((starcoin_bridge_tx_digest, starcoin_bridge_event_idx))
            .await
            .unwrap_err();
        let entry_ = starcoin_bridge_signer_with_cache
            .get_testing_only((starcoin_bridge_tx_digest, starcoin_bridge_event_idx))
            .await;
        assert!(entry_.is_none());

        // Mock a cacheable error such as no bridge events in tx position (empty event list)
        starcoin_bridge_client_mock.add_events_by_tx_digest(starcoin_bridge_tx_digest, vec![]);
        assert!(matches!(
            starcoin_bridge_signer_with_cache
                .sign((starcoin_bridge_tx_digest, starcoin_bridge_event_idx))
                .await,
            Err(BridgeError::NoBridgeEventsInTxPosition)
        ));
        let entry_ = starcoin_bridge_signer_with_cache
            .get_testing_only((starcoin_bridge_tx_digest, starcoin_bridge_event_idx))
            .await;
        assert_eq!(
            entry_.unwrap().unwrap_err(),
            BridgeError::NoBridgeEventsInTxPosition,
        );

        // TODO: test BridgeEventInUnrecognizedStarcoinPackage, StarcoinBridgeEvent::try_from_starcoin_bridge_event
        // and BridgeEventNotActionable to be cached

        // Test `sign` caches Ok result
        let emitted_event_1 = MoveTokenDepositedEvent {
            seq_num: 1,
            source_chain: BridgeChainId::StarcoinCustom as u8,
            sender_address: StarcoinAddress::random_for_testing_only().to_vec(),
            target_chain: BridgeChainId::EthCustom as u8,
            target_address: EthAddress::random().as_bytes().to_vec(),
            token_type: TOKEN_ID_USDT,
            amount_starcoin_bridge_adjusted: 12345,
        };

        init_all_struct_tags();

        let mut starcoin_bridge_event_1 = StarcoinEvent::random_for_testing();
        starcoin_bridge_event_1.type_ = StarcoinToEthTokenBridgeV1.get().unwrap().clone();
        starcoin_bridge_event_1.bcs = bcs::to_bytes(&emitted_event_1).unwrap();
        // Set block_number to a known value so finality check passes
        starcoin_bridge_event_1.id.block_number = 100;
        let starcoin_bridge_tx_digest = starcoin_bridge_event_1.id.tx_digest;

        let mut starcoin_bridge_event_2 = StarcoinEvent::random_for_testing();
        starcoin_bridge_event_2.type_ = StarcoinToEthTokenBridgeV1.get().unwrap().clone();
        starcoin_bridge_event_2.bcs = bcs::to_bytes(&emitted_event_1).unwrap();
        // Same block_number for finality check
        starcoin_bridge_event_2.id.block_number = 100;
        let starcoin_bridge_event_idx_2 = 1;

        // Set current block high enough so finality check passes (block 100 + 16 finality blocks)
        starcoin_bridge_client_mock.set_latest_block_number(200);
        starcoin_bridge_client_mock.add_events_by_tx_digest(
            starcoin_bridge_tx_digest,
            vec![starcoin_bridge_event_2.clone()],
        );

        starcoin_bridge_client_mock.add_events_by_tx_digest(
            starcoin_bridge_tx_digest,
            vec![
                starcoin_bridge_event_1.clone(),
                starcoin_bridge_event_2.clone(),
            ],
        );
        let signed_1 = starcoin_bridge_signer_with_cache
            .sign((starcoin_bridge_tx_digest, starcoin_bridge_event_idx))
            .await
            .unwrap();
        let signed_2 = starcoin_bridge_signer_with_cache
            .sign((starcoin_bridge_tx_digest, starcoin_bridge_event_idx_2))
            .await
            .unwrap();

        // Because the result is cached now, the verifier should not be called again.
        // Even though we remove the `add_events_by_tx_digest` mock, we will still get the same result.
        starcoin_bridge_client_mock.add_events_by_tx_digest(starcoin_bridge_tx_digest, vec![]);
        assert_eq!(
            starcoin_bridge_signer_with_cache
                .sign((starcoin_bridge_tx_digest, starcoin_bridge_event_idx))
                .await
                .unwrap(),
            signed_1
        );
        assert_eq!(
            starcoin_bridge_signer_with_cache
                .sign((starcoin_bridge_tx_digest, starcoin_bridge_event_idx_2))
                .await
                .unwrap(),
            signed_2
        );
    }

    #[tokio::test]
    async fn test_eth_signer_with_cache() {
        let (_, kp): (_, BridgeAuthorityKeyPair) = get_key_pair();
        let signer = Arc::new(kp);
        let eth_mock_provider = EthMockProvider::default();
        let contract_address = EthAddress::random();
        let eth_client = EthClient::new_mocked(
            eth_mock_provider.clone(),
            HashSet::from_iter(vec![contract_address]),
        );
        let eth_verifier = EthActionVerifier {
            eth_client: Arc::new(eth_client),
        };
        let metrics = Arc::new(BridgeMetrics::new_for_testing());
        let eth_signer_with_cache =
            SignerWithCache::new(signer.clone(), eth_verifier, metrics.clone());

        // Cache starts empty for unseen key
        let eth_tx_hash = TxHash::random();
        let eth_event_idx = 42;
        assert!(eth_signer_with_cache
            .get_testing_only((eth_tx_hash, eth_event_idx))
            .await
            .is_none());

        // Test `sign` caches Ok result
        let eth_tx_hash = TxHash::random();
        let eth_event_idx = 0;
        let (log, _action) = get_test_log_and_action(contract_address, eth_tx_hash, eth_event_idx);
        eth_mock_provider
            .add_response::<[TxHash; 1], TransactionReceipt, TransactionReceipt>(
                "eth_getTransactionReceipt",
                [log.transaction_hash.unwrap()],
                TransactionReceipt {
                    transaction_hash: eth_tx_hash,
                    status: Some(ethers::types::U64::from(1)),
                    block_number: log.block_number,
                    logs: vec![log.clone()],
                    ..Default::default()
                },
            )
            .unwrap();
        mock_last_finalized_block(&eth_mock_provider, log.block_number.unwrap().as_u64());

        eth_signer_with_cache
            .sign((eth_tx_hash, eth_event_idx))
            .await
            .unwrap();
        let entry_ = eth_signer_with_cache
            .get_testing_only((eth_tx_hash, eth_event_idx))
            .await;
        entry_.unwrap().unwrap();
    }

    // TODO: add tests for BridgeRequestHandler (need to hook up local eth node)

    #[tokio::test]
    async fn test_eth_rejects_non_usdt_token() {
        // Construct an ETH log with token_id=3 (USDC) to verify the hardcoded
        // USDT-only check rejects it.
        let (_, kp): (_, BridgeAuthorityKeyPair) = get_key_pair();
        let signer = Arc::new(kp);
        let eth_mock_provider = EthMockProvider::default();
        let contract_address = EthAddress::random();
        let eth_client = EthClient::new_mocked(
            eth_mock_provider.clone(),
            HashSet::from_iter(vec![contract_address]),
        );
        let eth_verifier = EthActionVerifier {
            eth_client: Arc::new(eth_client),
        };
        let metrics = Arc::new(BridgeMetrics::new_for_testing());
        let mut eth_signer_with_cache =
            SignerWithCache::new(signer.clone(), eth_verifier, metrics.clone());

        let eth_tx_hash = TxHash::random();
        let eth_event_idx = 0;

        // Build a log with token_id=3 (USDC) directly
        let starcoin_bridge_address: StarcoinAddress = StarcoinAddress::random_for_testing_only();
        let target_address = {
            use fastcrypto::encoding::{Encoding, Hex};
            Hex::decode(&starcoin_bridge_address.to_string()).unwrap()
        };
        let encoded = ethers::abi::encode(&[
            ethers::abi::Token::Uint(ethers::types::U256::from(TOKEN_ID_USDC)), // USDC
            ethers::abi::Token::Uint(ethers::types::U256::from(10000000u64)),
            ethers::abi::Token::Address(EthAddress::random()),
            ethers::abi::Token::Bytes(target_address),
        ]);
        let log = ethers::types::Log {
            address: contract_address,
            topics: vec![
                ethers::abi::long_signature(
                    "TokensDeposited",
                    &[
                        ethers::abi::ParamType::Uint(8),
                        ethers::abi::ParamType::Uint(64),
                        ethers::abi::ParamType::Uint(8),
                        ethers::abi::ParamType::Uint(8),
                        ethers::abi::ParamType::Uint(64),
                        ethers::abi::ParamType::Address,
                        ethers::abi::ParamType::Bytes,
                    ],
                ),
                hex_literal::hex!(
                    "0000000000000000000000000000000000000000000000000000000000000001"
                )
                .into(),
                hex_literal::hex!(
                    "0000000000000000000000000000000000000000000000000000000000000010"
                )
                .into(),
                hex_literal::hex!(
                    "000000000000000000000000000000000000000000000000000000000000000b"
                )
                .into(),
            ],
            data: encoded.into(),
            block_hash: Some(TxHash::random()),
            block_number: Some(1.into()),
            transaction_hash: Some(eth_tx_hash),
            log_index: Some(0.into()),
            ..Default::default()
        };
        eth_mock_provider
            .add_response::<[TxHash; 1], TransactionReceipt, TransactionReceipt>(
                "eth_getTransactionReceipt",
                [eth_tx_hash],
                TransactionReceipt {
                    transaction_hash: eth_tx_hash,
                    status: Some(ethers::types::U64::from(1)),
                    block_number: log.block_number,
                    logs: vec![log.clone()],
                    ..Default::default()
                },
            )
            .unwrap();
        mock_last_finalized_block(&eth_mock_provider, log.block_number.unwrap().as_u64());

        // Should reject USDC token
        let result = eth_signer_with_cache
            .sign((eth_tx_hash, eth_event_idx))
            .await;
        assert!(
            matches!(result, Err(BridgeError::UnsupportedTokenId(TOKEN_ID_USDC))),
            "Expected UnsupportedTokenId({}), got: {:?}",
            TOKEN_ID_USDC,
            result
        );

        // Verify the error is cached (deterministic, not transient)
        let entry = eth_signer_with_cache
            .get_testing_only((eth_tx_hash, eth_event_idx))
            .await;
        assert!(matches!(
            entry.unwrap(),
            Err(BridgeError::UnsupportedTokenId(TOKEN_ID_USDC))
        ));
    }

    #[tokio::test]
    async fn test_eth_allows_usdt_token() {
        // get_test_log_and_action now produces token_id=4 (USDT), should succeed
        let (_, kp): (_, BridgeAuthorityKeyPair) = get_key_pair();
        let signer = Arc::new(kp);
        let eth_mock_provider = EthMockProvider::default();
        let contract_address = EthAddress::random();
        let eth_client = EthClient::new_mocked(
            eth_mock_provider.clone(),
            HashSet::from_iter(vec![contract_address]),
        );
        let eth_verifier = EthActionVerifier {
            eth_client: Arc::new(eth_client),
        };
        let metrics = Arc::new(BridgeMetrics::new_for_testing());
        let mut eth_signer_with_cache =
            SignerWithCache::new(signer.clone(), eth_verifier, metrics.clone());

        let eth_tx_hash = TxHash::random();
        let eth_event_idx = 0;
        let (log, _action) = get_test_log_and_action(contract_address, eth_tx_hash, eth_event_idx);
        eth_mock_provider
            .add_response::<[TxHash; 1], TransactionReceipt, TransactionReceipt>(
                "eth_getTransactionReceipt",
                [log.transaction_hash.unwrap()],
                TransactionReceipt {
                    transaction_hash: eth_tx_hash,
                    status: Some(ethers::types::U64::from(1)),
                    block_number: log.block_number,
                    logs: vec![log.clone()],
                    ..Default::default()
                },
            )
            .unwrap();
        mock_last_finalized_block(&eth_mock_provider, log.block_number.unwrap().as_u64());

        // Should succeed because token_id=4 is USDT
        eth_signer_with_cache
            .sign((eth_tx_hash, eth_event_idx))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_starcoin_rejects_non_usdt_token() {
        let (_, kp): (_, BridgeAuthorityKeyPair) = get_key_pair();
        let signer = Arc::new(kp);
        let starcoin_bridge_client_mock = StarcoinMockClient::default();
        let starcoin_bridge_verifier = StarcoinActionVerifier {
            starcoin_bridge_client: Arc::new(StarcoinClient::new_for_testing(
                starcoin_bridge_client_mock.clone(),
            )),
        };
        let metrics = Arc::new(BridgeMetrics::new_for_testing());
        let mut starcoin_bridge_signer_with_cache =
            SignerWithCache::new(signer.clone(), starcoin_bridge_verifier, metrics);

        init_all_struct_tags();

        let emitted_event = MoveTokenDepositedEvent {
            seq_num: 1,
            source_chain: BridgeChainId::StarcoinCustom as u8,
            sender_address: StarcoinAddress::random_for_testing_only().to_vec(),
            target_chain: BridgeChainId::EthCustom as u8,
            target_address: EthAddress::random().as_bytes().to_vec(),
            token_type: TOKEN_ID_USDC, // token_id=3, not USDT
            amount_starcoin_bridge_adjusted: 12345,
        };

        let mut starcoin_bridge_event = StarcoinEvent::random_for_testing();
        starcoin_bridge_event.type_ = StarcoinToEthTokenBridgeV1.get().unwrap().clone();
        starcoin_bridge_event.bcs = bcs::to_bytes(&emitted_event).unwrap();
        // Set block_number to known value for finality check
        starcoin_bridge_event.id.block_number = 100;
        let starcoin_bridge_tx_digest = starcoin_bridge_event.id.tx_digest;

        // Set current block high enough so finality check passes first
        starcoin_bridge_client_mock.set_latest_block_number(200);
        starcoin_bridge_client_mock
            .add_events_by_tx_digest(starcoin_bridge_tx_digest, vec![starcoin_bridge_event]);

        // Should reject because token_id=3 is not USDT
        let result = starcoin_bridge_signer_with_cache
            .sign((starcoin_bridge_tx_digest, 0))
            .await;
        assert!(
            matches!(result, Err(BridgeError::UnsupportedTokenId(TOKEN_ID_USDC))),
            "Expected UnsupportedTokenId({}), got: {:?}",
            TOKEN_ID_USDC,
            result
        );
    }

    #[tokio::test]
    async fn test_tx_not_found_negative_cache() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingNotFoundVerifier {
            calls: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl ActionVerifier<(TxHash, u16)> for CountingNotFoundVerifier {
            fn name(&self) -> &'static str {
                "CountingNotFoundVerifier"
            }

            async fn verify(&self, _key: (TxHash, u16)) -> BridgeResult<BridgeAction> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Err(BridgeError::TxNotFound)
            }
        }

        let (_, kp): (_, BridgeAuthorityKeyPair) = get_key_pair();
        let calls = Arc::new(AtomicUsize::new(0));
        let verifier = CountingNotFoundVerifier {
            calls: calls.clone(),
        };
        let metrics = Arc::new(BridgeMetrics::new_for_testing());
        let signer = SignerWithCache::new(Arc::new(kp), verifier, metrics)
            .with_negative_cache_ttl(Duration::from_millis(80));

        let tx_hash = TxHash::random();
        let key0 = (tx_hash, 0);
        let key1 = (tx_hash, 1);
        assert!(matches!(
            signer.sign(key0).await,
            Err(BridgeError::TxNotFound)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // TxNotFound must NOT pollute positive cache.
        assert!(signer.get_testing_only(key0).await.is_none());

        // Second call within TTL hits negative cache even for a DIFFERENT event_idx
        // on the same TxHash (prevents event_idx iteration bypass).
        assert!(matches!(
            signer.sign(key1).await,
            Err(BridgeError::TxNotFound)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // After TTL expires, verifier is called again.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(matches!(
            signer.sign(key0).await,
            Err(BridgeError::TxNotFound)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_signer_concurrent_dispatch_not_head_of_line_blocked() {
        struct SlowAndFastVerifier {
            slow_txs: HashSet<TxHash>,
            gate: Arc<tokio::sync::Notify>,
            cached_action: BridgeAction,
            cached_key: (TxHash, u16),
        }

        #[async_trait::async_trait]
        impl ActionVerifier<(TxHash, u16)> for SlowAndFastVerifier {
            fn name(&self) -> &'static str {
                "SlowAndFastVerifier"
            }

            async fn verify(&self, key: (TxHash, u16)) -> BridgeResult<BridgeAction> {
                if key == self.cached_key {
                    return Ok(self.cached_action.clone());
                }
                if self.slow_txs.contains(&key.0) {
                    self.gate.notified().await;
                }
                Err(BridgeError::TxNotFound)
            }
        }

        let registry = prometheus::Registry::new();
        starcoin_metrics::init_metrics(&registry);
        let (_, kp): (_, BridgeAuthorityKeyPair) = get_key_pair();
        let cached_key = (TxHash::random(), 0);
        let (_, cached_action) =
            get_test_log_and_action(EthAddress::random(), cached_key.0, cached_key.1);
        let slow_keys: Vec<(TxHash, u16)> = (0..MAX_CONCURRENT_SIGN_REQUESTS)
            .map(|_| (TxHash::random(), 0))
            .collect();
        let slow_txs: HashSet<TxHash> = slow_keys.iter().map(|(h, _)| *h).collect();
        let gate = Arc::new(tokio::sync::Notify::new());
        let verifier = SlowAndFastVerifier {
            slow_txs,
            gate: gate.clone(),
            cached_action,
            cached_key,
        };
        let metrics = Arc::new(BridgeMetrics::new_for_testing());
        let (tx, rx) = starcoin_metrics::metered_channel::channel(
            64,
            &starcoin_metrics::get_metrics()
                .unwrap()
                .channel_inflight
                .with_label_values(&["test_concurrent_sign"]),
        );
        let handle = SignerWithCache::new(Arc::new(kp), verifier, metrics).spawn(rx);

        // Warm positive cache with one valid action.
        let (warm_tx, warm_rx) = oneshot::channel();
        tx.send((cached_key, warm_tx)).await.unwrap();
        assert!(warm_rx.await.unwrap().is_ok());

        // Saturate ALL MAX_CONCURRENT_SIGN_REQUESTS permits with slow uncached keys.
        let mut slow_rxs = Vec::new();
        for key in slow_keys {
            let (s_tx, s_rx) = oneshot::channel();
            tx.send((key, s_tx)).await.unwrap();
            slow_rxs.push(s_rx);
        }
        tokio::task::yield_now().await;

        // Cached hit MUST return immediately even when all 16 permits are saturated.
        let (hit_tx, hit_rx) = oneshot::channel();
        tx.send((cached_key, hit_tx)).await.unwrap();
        let hit_res = tokio::time::timeout(Duration::from_secs(2), hit_rx)
            .await
            .expect("cache hit was blocked by saturated verification permits")
            .unwrap();
        assert!(hit_res.is_ok());

        gate.notify_waiters();
        for s_rx in slow_rxs {
            let res = tokio::time::timeout(Duration::from_secs(2), s_rx)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(res, Err(BridgeError::TxNotFound)));
        }
        handle.abort();
    }
}
