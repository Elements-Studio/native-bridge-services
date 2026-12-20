// Copyright (c) Starcoin, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Background-refreshed cache for `/status` (bridge paused flags).
//!
//! Previously every `GET /status` built an untimed `reqwest::Client::new()` and called
//! Ethereum and Starcoin RPCs serially, so transient public ETH RPC stalls made the
//! indexer API itself appear down to monitors.

use crate::api::types::BridgeStatusResponse;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
use tracing::{error, warn};

/// Background refresh cadence for chain pause state.
pub(super) const DEFAULT_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
/// How long a cached pause state may be served without a successful refresh before reporting stale.
pub(super) const DEFAULT_MAX_STALE: Duration = Duration::from_secs(180);
/// Per-request timeout for status RPC calls.
pub(super) const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_TCP_KEEPALIVE: Duration = Duration::from_secs(30);

/// Configuration for [`StatusCache`].
#[derive(Debug, Clone)]
pub struct StatusCacheConfig {
    pub eth_rpc_url: String,
    pub eth_bridge_address: String,
    pub starcoin_rpc_url: String,
    pub stc_bridge_address: String,
    pub refresh_interval: Duration,
    pub max_stale: Duration,
    pub request_timeout: Duration,
}

impl StatusCacheConfig {
    pub fn new(
        eth_rpc_url: String,
        eth_bridge_address: String,
        starcoin_rpc_url: String,
        stc_bridge_address: String,
    ) -> Self {
        Self {
            eth_rpc_url,
            eth_bridge_address,
            starcoin_rpc_url,
            stc_bridge_address,
            refresh_interval: DEFAULT_REFRESH_INTERVAL,
            max_stale: DEFAULT_MAX_STALE,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        }
    }
}

#[derive(Debug, Default, Clone)]
struct ChainPauseState {
    last_known: Option<(bool, Instant)>,
    last_error: Option<String>,
}

#[derive(Debug, Default, Clone)]
struct StatusSnapshot {
    initialized: bool,
    eth: ChainPauseState,
    stc: ChainPauseState,
}

/// Cached bridge pause status refreshed in the background with bounded HTTP timeouts.
pub struct StatusCache {
    config: StatusCacheConfig,
    http_client: reqwest::Client,
    snapshot: RwLock<StatusSnapshot>,
    refresh_lock: Mutex<()>,
}

impl StatusCache {
    pub fn new(config: StatusCacheConfig) -> Arc<Self> {
        assert!(
            !config.refresh_interval.is_zero(),
            "status cache refresh_interval must be non-zero"
        );
        assert!(
            !config.max_stale.is_zero(),
            "status cache max_stale must be non-zero"
        );
        assert!(
            !config.request_timeout.is_zero(),
            "status cache request_timeout must be non-zero"
        );

        let connect_timeout = DEFAULT_CONNECT_TIMEOUT.min(config.request_timeout);
        let http_client = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .timeout(config.request_timeout)
            .tcp_keepalive(Some(DEFAULT_TCP_KEEPALIVE))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("Failed to build reqwest client for status cache");

        Arc::new(Self {
            config,
            http_client,
            snapshot: RwLock::new(StatusSnapshot::default()),
            refresh_lock: Mutex::new(()),
        })
    }

    /// Spawn a background task that refreshes immediately and then every `refresh_interval`.
    pub fn spawn_refresh_loop(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let cache = Arc::clone(self);
        let refresh_interval = cache.config.refresh_interval;
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(refresh_interval);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                cache.refresh_once().await;
            }
        })
    }

    /// Return cached pause status without blocking on RPCs once initialized.
    ///
    /// Before the first refresh finishes, cold-start fetching runs in a spawned task guarded
    /// by `refresh_lock` so caller cancellation cannot abort an in-flight fetch or reset
    /// the timeout clock for concurrent waiters.
    pub async fn get_status(self: &Arc<Self>) -> BridgeStatusResponse {
        {
            let snap = self.snapshot.read().await;
            if snap.initialized {
                return build_response(&snap, Instant::now(), self.config.max_stale);
            }
        }

        let cache = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let _guard = cache.refresh_lock.lock().await;
            {
                let snap = cache.snapshot.read().await;
                if snap.initialized {
                    return snap.clone();
                }
            }
            cache.fetch_and_update().await
        });

        let snap = match handle.await {
            Ok(snap) => snap,
            Err(_) => self.snapshot.read().await.clone(),
        };
        build_response(&snap, Instant::now(), self.config.max_stale)
    }

    /// Refresh both chains concurrently and update each chain's snapshot independently.
    pub async fn refresh_once(&self) {
        let _guard = self.refresh_lock.lock().await;
        let _ = self.fetch_and_update().await;
    }

    async fn fetch_and_update(&self) -> StatusSnapshot {
        let eth_fut = async {
            let res = query_eth_paused(
                &self.http_client,
                &self.config.eth_rpc_url,
                &self.config.eth_bridge_address,
            )
            .await;
            let now = Instant::now();
            let mut snap = self.snapshot.write().await;
            update_chain_state(&mut snap.eth, "ETH", res, now);
        };
        let stc_fut = async {
            let res = query_stc_frozen(
                &self.http_client,
                &self.config.starcoin_rpc_url,
                &self.config.stc_bridge_address,
            )
            .await;
            let now = Instant::now();
            let mut snap = self.snapshot.write().await;
            update_chain_state(&mut snap.stc, "Starcoin", res, now);
        };
        tokio::join!(eth_fut, stc_fut);

        let mut snap = self.snapshot.write().await;
        snap.initialized = true;
        snap.clone()
    }
}

fn update_chain_state(
    state: &mut ChainPauseState,
    label: &str,
    result: Result<bool, String>,
    now: Instant,
) {
    match result {
        Ok(paused) => {
            state.last_known = Some((paused, now));
            state.last_error = None;
        }
        Err(err) => {
            match state.last_known {
                Some((_, updated_at)) => {
                    warn!(
                        chain = label,
                        stale_secs = now.saturating_duration_since(updated_at).as_secs(),
                        error = %err,
                        "Failed to refresh bridge pause status; keeping last known value"
                    );
                }
                None => {
                    error!(
                        chain = label,
                        error = %err,
                        "Failed to fetch initial bridge pause status"
                    );
                }
            }
            state.last_error = Some(err);
        }
    }
}

fn resolve_chain_response(
    state: &ChainPauseState,
    label: &str,
    now: Instant,
    max_stale: Duration,
) -> (bool, Option<String>) {
    match state.last_known {
        Some((paused, updated_at)) => {
            let age = now.saturating_duration_since(updated_at);
            if age > max_stale {
                let err = state.last_error.as_deref().unwrap_or("no recent refresh");
                (
                    paused,
                    Some(format!("{label} (stale {}s): {err}", age.as_secs())),
                )
            } else {
                (paused, None)
            }
        }
        None => {
            let err = state.last_error.as_deref().unwrap_or("not yet initialized");
            (false, Some(format!("{label}: {err}")))
        }
    }
}

fn build_response(
    snap: &StatusSnapshot,
    now: Instant,
    max_stale: Duration,
) -> BridgeStatusResponse {
    let (eth_paused, eth_err) = resolve_chain_response(&snap.eth, "ETH", now, max_stale);
    let (stc_paused, stc_err) = resolve_chain_response(&snap.stc, "Starcoin", now, max_stale);
    let mut errors = Vec::new();
    if let Some(err) = eth_err {
        errors.push(err);
    }
    if let Some(err) = stc_err {
        errors.push(err);
    }
    BridgeStatusResponse {
        eth_paused,
        stc_paused,
        errors,
    }
}

/// Extract a non-null JSON-RPC `"error"` field if present.
fn extract_rpc_error(result: &Value) -> Option<&Value> {
    result.get("error").filter(|e| !e.is_null())
}

/// Parse an ABI-encoded 32-byte boolean word returned by `paused()`.
fn parse_eth_paused_hex(hex_result: &str) -> Result<bool, String> {
    let Some(digits) = hex_result.strip_prefix("0x") else {
        return Err(format!(
            "Invalid paused() response (missing 0x prefix): {hex_result}"
        ));
    };
    if digits.len() != 64 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "Invalid paused() response (expected 64 hex chars): {hex_result}"
        ));
    }
    let (prefix, last) = digits.split_at(63);
    if !prefix.bytes().all(|b| b == b'0') {
        return Err(format!(
            "Invalid paused() response (non-boolean word): {hex_result}"
        ));
    }
    match last {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(format!(
            "Invalid paused() response (non-boolean word): {hex_result}"
        )),
    }
}

/// Parse ETH `eth_call` JSON-RPC response for `paused()`.
fn parse_eth_paused_response(result: &Value) -> Result<bool, String> {
    if let Some(error) = extract_rpc_error(result) {
        return Err(format!("RPC error: {error}"));
    }
    let hex_result = result["result"].as_str().ok_or("Missing result field")?;
    parse_eth_paused_hex(hex_result)
}

/// Parse Starcoin `Bridge::Bridge` resource response.
///
/// Mainnet stores the flag at `result.json.inner.paused`; legacy deployments may expose
/// `result.json.is_frozen`. A malformed `inner.paused` is an error (never falls through
/// to `is_frozen`), and missing/non-boolean values return `Err` so a real pause can never
/// be silently masked as `false`.
fn parse_stc_paused_resource(result: &Value) -> Result<bool, String> {
    if let Some(error) = extract_rpc_error(result) {
        return Err(format!("RPC error: {error}"));
    }
    let json_val = &result["result"]["json"];
    if let Some(inner_paused) = json_val["inner"].get("paused") {
        return inner_paused
            .as_bool()
            .ok_or_else(|| "Field inner.paused is not a boolean".to_string());
    }
    if let Some(is_frozen) = json_val.get("is_frozen") {
        return is_frozen
            .as_bool()
            .ok_or_else(|| "Field is_frozen is not a boolean".to_string());
    }
    Err("Missing boolean paused/is_frozen field in Bridge resource".to_string())
}

async fn query_eth_paused(
    client: &reqwest::Client,
    rpc_url: &str,
    eth_bridge_addr: &str,
) -> Result<bool, String> {
    if rpc_url.is_empty() {
        return Err("RPC URL not configured".to_string());
    }
    if eth_bridge_addr.is_empty() {
        return Err("ETH bridge address not configured".to_string());
    }

    // paused() selector = 0x5c975abb
    let response = client
        .post(rpc_url)
        .json(&json!({
            "jsonrpc": "2.0",
            "method": "eth_call",
            "params": [{
                "to": eth_bridge_addr,
                "data": "0x5c975abb"
            }, "latest"],
            "id": 1
        }))
        .send()
        .await
        .map_err(|e| format!("HTTP request failed: {e}"))?
        .error_for_status()
        .map_err(|e| format!("HTTP status error: {e}"))?;

    let result: Value = response
        .json()
        .await
        .map_err(|e| format!("Failed to parse response: {e}"))?;

    parse_eth_paused_response(&result)
}

async fn query_stc_frozen(
    client: &reqwest::Client,
    rpc_url: &str,
    stc_bridge_addr: &str,
) -> Result<bool, String> {
    if rpc_url.is_empty() {
        return Err("RPC URL not configured".to_string());
    }
    if stc_bridge_addr.is_empty() {
        return Err("Starcoin bridge address not configured".to_string());
    }

    let resource_type = format!("{stc_bridge_addr}::Bridge::Bridge");
    let response = client
        .post(rpc_url)
        .json(&json!({
            "jsonrpc": "2.0",
            "method": "state.get_resource",
            "params": [stc_bridge_addr, resource_type, {"decode": true}],
            "id": 1
        }))
        .send()
        .await
        .map_err(|e| format!("HTTP request failed: {e}"))?
        .error_for_status()
        .map_err(|e| format!("HTTP status error: {e}"))?;

    let result: Value = response
        .json()
        .await
        .map_err(|e| format!("Failed to parse response: {e}"))?;

    parse_stc_paused_resource(&result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn test_parse_eth_paused_hex_and_response() {
        let zero_word = format!("0x{}", "0".repeat(64));
        let one_word = format!("0x{}1", "0".repeat(63));
        let two_word = format!("0x{}2", "0".repeat(63));
        let high_bit_zero_tail = format!("0x1{}0", "0".repeat(62));
        let upper_prefix = format!("0X{}", "0".repeat(64));
        let upper_hex = format!("0x{}A", "0".repeat(63));

        assert_eq!(parse_eth_paused_hex(&zero_word), Ok(false));
        assert_eq!(parse_eth_paused_hex(&one_word), Ok(true));
        assert!(parse_eth_paused_hex("0x").is_err());
        assert!(parse_eth_paused_hex("0x01").is_err());
        assert!(parse_eth_paused_hex(&"0".repeat(64)).is_err());
        assert!(parse_eth_paused_hex(&two_word).is_err());
        assert!(parse_eth_paused_hex(&high_bit_zero_tail).is_err());
        assert!(parse_eth_paused_hex(&upper_prefix).is_err());
        assert!(parse_eth_paused_hex(&upper_hex).is_err());
        assert!(parse_eth_paused_hex(&format!("0x{}z", "0".repeat(63))).is_err());

        assert_eq!(
            parse_eth_paused_response(
                &json!({"jsonrpc": "2.0", "id": 1, "error": null, "result": one_word})
            ),
            Ok(true)
        );
        assert!(
            parse_eth_paused_response(&json!({"jsonrpc": "2.0", "id": 1, "result": null})).is_err()
        );
        assert!(parse_eth_paused_response(
            &json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32000}})
        )
        .is_err());
    }

    #[test]
    fn test_parse_stc_paused_resource() {
        assert_eq!(
            parse_stc_paused_resource(&json!({"result": {"json": {"inner": {"paused": false}}}})),
            Ok(false)
        );
        assert_eq!(
            parse_stc_paused_resource(&json!({
                "error": null,
                "result": {"json": {"inner": {"paused": true}}}
            })),
            Ok(true)
        );
        assert_eq!(
            parse_stc_paused_resource(&json!({"result": {"json": {"is_frozen": true}}})),
            Ok(true)
        );
        assert_eq!(
            parse_stc_paused_resource(&json!({"result": {"json": {"is_frozen": false}}})),
            Ok(false)
        );
        // Malformed inner.paused must NOT fall through to legacy is_frozen: false.
        assert!(parse_stc_paused_resource(&json!({
            "result": {"json": {"inner": {"paused": "true"}, "is_frozen": false}}
        }))
        .is_err());
        assert!(parse_stc_paused_resource(&json!({
            "result": {"json": {"inner": {"paused": null}, "is_frozen": false}}
        }))
        .is_err());
        assert!(parse_stc_paused_resource(&json!({"result": {"json": {"inner": {}}}})).is_err());
        assert!(parse_stc_paused_resource(&json!({"error": {"code": -32000}})).is_err());
    }

    #[test]
    fn test_status_cache_preserves_paused_and_boundary_semantics() {
        let now = Instant::now();
        let max_stale = Duration::from_secs(60);

        // Exact max_stale boundary is still non-stale.
        let exact_snap = StatusSnapshot {
            initialized: true,
            eth: ChainPauseState {
                last_known: Some((true, now - max_stale)),
                last_error: Some("transient".to_string()),
            },
            stc: ChainPauseState {
                last_known: Some((false, now - Duration::from_secs(10))),
                last_error: None,
            },
        };
        let exact_resp = build_response(&exact_snap, now, max_stale);
        assert!(exact_resp.eth_paused);
        assert!(!exact_resp.stc_paused);
        assert!(exact_resp.errors.is_empty());

        // Past max_stale preserves paused=true and surfaces error.
        let stale_snap = StatusSnapshot {
            initialized: true,
            eth: ChainPauseState {
                last_known: Some((true, now - Duration::from_secs(90))),
                last_error: Some("timeout".to_string()),
            },
            stc: ChainPauseState {
                last_known: None,
                last_error: Some("unreachable".to_string()),
            },
        };
        let stale_resp = build_response(&stale_snap, now, max_stale);
        assert!(stale_resp.eth_paused);
        assert!(!stale_resp.stc_paused);
        assert_eq!(stale_resp.errors.len(), 2);
        assert!(stale_resp.errors[0].starts_with("ETH (stale 90s): timeout"));
        assert_eq!(stale_resp.errors[1], "Starcoin: unreachable");
    }

    #[test]
    #[should_panic(expected = "refresh_interval must be non-zero")]
    fn test_status_cache_rejects_zero_refresh_interval() {
        let mut cfg = StatusCacheConfig::new(
            "http://127.0.0.1:1".into(),
            "0x1".into(),
            "http://127.0.0.1:1".into(),
            "0x1".into(),
        );
        cfg.refresh_interval = Duration::ZERO;
        let _ = StatusCache::new(cfg);
    }

    #[test]
    #[should_panic(expected = "max_stale must be non-zero")]
    fn test_status_cache_rejects_zero_max_stale() {
        let mut cfg = StatusCacheConfig::new(
            "http://127.0.0.1:1".into(),
            "0x1".into(),
            "http://127.0.0.1:1".into(),
            "0x1".into(),
        );
        cfg.max_stale = Duration::ZERO;
        let _ = StatusCache::new(cfg);
    }

    #[test]
    #[should_panic(expected = "request_timeout must be non-zero")]
    fn test_status_cache_rejects_zero_request_timeout() {
        let mut cfg = StatusCacheConfig::new(
            "http://127.0.0.1:1".into(),
            "0x1".into(),
            "http://127.0.0.1:1".into(),
            "0x1".into(),
        );
        cfg.request_timeout = Duration::ZERO;
        let _ = StatusCache::new(cfg);
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        let header_end = loop {
            let n = stream.read(&mut tmp).await.expect("read HTTP headers");
            if n == 0 {
                return String::new();
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]);
        let content_length: usize = headers
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.eq_ignore_ascii_case("content-length") {
                    v.trim().parse().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_length {
            let n = stream.read(&mut tmp).await.expect("read HTTP body");
            assert!(n > 0, "unexpected EOF reading HTTP body");
            buf.extend_from_slice(&tmp[..n]);
        }
        String::from_utf8_lossy(&buf[header_end..header_end + content_length]).into_owned()
    }

    async fn spawn_json_server(
        body: String,
        fail: Arc<AtomicBool>,
        hits: Arc<AtomicUsize>,
        delay: Duration,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = read_http_request(&mut stream).await;
                hits.fetch_add(1, Ordering::SeqCst);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let (status, payload) = if fail.load(Ordering::SeqCst) {
                    ("503 Service Unavailable", "upstream error".to_string())
                } else {
                    ("200 OK", body.clone())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (url, handle)
    }

    #[tokio::test]
    async fn test_status_cache_coalesces_cold_start_and_serves_cache() {
        let eth_fail = Arc::new(AtomicBool::new(false));
        let stc_fail = Arc::new(AtomicBool::new(false));
        let eth_hits = Arc::new(AtomicUsize::new(0));
        let stc_hits = Arc::new(AtomicUsize::new(0));

        let eth_body = format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":"0x{}1"}}"#,
            "0".repeat(63)
        );
        let stc_body =
            r#"{"jsonrpc":"2.0","id":1,"result":{"json":{"inner":{"paused":false}}}}"#.to_string();

        let (eth_url, eth_srv) = spawn_json_server(
            eth_body,
            eth_fail.clone(),
            eth_hits.clone(),
            Duration::from_millis(50),
        )
        .await;
        let (stc_url, stc_srv) = spawn_json_server(
            stc_body,
            stc_fail.clone(),
            stc_hits.clone(),
            Duration::from_millis(50),
        )
        .await;

        let mut cfg = StatusCacheConfig::new(eth_url, "0x1234".into(), stc_url, "0x5678".into());
        cfg.max_stale = Duration::from_secs(60);
        cfg.request_timeout = Duration::from_secs(2);
        let cache = StatusCache::new(cfg);

        // Four concurrent cold-start callers must coalesce into exactly 1 fetch per chain.
        let (r1, r2, r3, r4) = tokio::join!(
            cache.get_status(),
            cache.get_status(),
            cache.get_status(),
            cache.get_status()
        );
        for r in [&r1, &r2, &r3, &r4] {
            assert!(r.eth_paused);
            assert!(!r.stc_paused);
            assert!(r.errors.is_empty());
        }
        assert_eq!(eth_hits.load(Ordering::SeqCst), 1);
        assert_eq!(stc_hits.load(Ordering::SeqCst), 1);

        // Refresh against failing upstreams keeps cached values without errors within max_stale.
        eth_fail.store(true, Ordering::SeqCst);
        stc_fail.store(true, Ordering::SeqCst);
        cache.refresh_once().await;
        assert_eq!(eth_hits.load(Ordering::SeqCst), 2);
        assert_eq!(stc_hits.load(Ordering::SeqCst), 2);

        // Subsequent get_status() calls must hit memory only (zero upstream requests).
        for _ in 0..3 {
            let cached = cache.get_status().await;
            assert!(cached.eth_paused);
            assert!(!cached.stc_paused);
            assert!(cached.errors.is_empty());
        }
        assert_eq!(eth_hits.load(Ordering::SeqCst), 2);
        assert_eq!(stc_hits.load(Ordering::SeqCst), 2);

        eth_srv.abort();
        stc_srv.abort();
    }

    #[tokio::test]
    async fn test_status_cache_concurrent_timeouts_do_not_hang() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });

        let mut cfg = StatusCacheConfig::new(url.clone(), "0x1234".into(), url, "0x5678".into());
        cfg.request_timeout = Duration::from_millis(300);
        let cache = StatusCache::new(cfg);

        let start = Instant::now();
        cache.refresh_once().await;
        let elapsed = start.elapsed();
        // Both chains time out concurrently (~300ms), not serially (~600ms).
        assert!(
            elapsed < Duration::from_millis(550),
            "refresh_once took too long (expected concurrent timeouts): {elapsed:?}"
        );

        let resp = cache.get_status().await;
        assert!(!resp.eth_paused);
        assert!(!resp.stc_paused);
        assert_eq!(resp.errors.len(), 2);
        assert!(
            resp.errors
                .iter()
                .any(|e| e.starts_with("ETH:") && e.contains("timed out")),
            "expected ETH timeout error, got: {:?}",
            resp.errors
        );
        assert!(
            resp.errors
                .iter()
                .any(|e| e.starts_with("Starcoin:") && e.contains("timed out")),
            "expected Starcoin timeout error, got: {:?}",
            resp.errors
        );

        server.abort();
    }
}
