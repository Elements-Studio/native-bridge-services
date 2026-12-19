// Copyright (c) Starcoin, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::metrics::BridgeMetrics;
use ethers::providers::{Http, HttpClientError, JsonRpcClient, Provider};
use serde::{de::DeserializeOwned, Serialize};
use std::fmt::Debug;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use url::{ParseError, Url};

/// Minimum delay between requests to avoid rate limiting (in milliseconds)
/// Increased from 1000ms to 2000ms to reduce query frequency and avoid rate limits
const MIN_REQUEST_DELAY_MS: u64 = 2000;

/// Semaphore to limit concurrent requests to avoid overwhelming the provider
/// Reduced from 5 to 2 to prevent burst requests during startup
const MAX_CONCURRENT_REQUESTS: usize = 2;

/// Per-request timeout applied to every outbound ETH JSON-RPC call.
/// Without this, `ethers::providers::Http::new` uses a default `reqwest::Client`
/// with no timeout, so two hung connections permanently occupy both semaphore permits.
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// TCP connect timeout for outbound ETH JSON-RPC connections.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// TCP keepalive interval so half-open sockets are detected by the OS.
const DEFAULT_TCP_KEEPALIVE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct MeteredEthHttpProvier {
    inner: Http,
    metrics: Arc<BridgeMetrics>,
    /// Semaphore to limit concurrent requests
    semaphore: Arc<tokio::sync::Semaphore>,
    /// Last request time to enforce minimum delay between requests
    last_request_time: Arc<Mutex<Instant>>,
}

fn contains_rate_limit_phrase(s: &str) -> bool {
    let lower = s.to_lowercase();
    lower.contains("rate limit")
        || lower.contains("too many requests")
        || lower.contains("quota exceeded")
}

fn is_rate_limit_error<R>(result: &Result<R, HttpClientError>) -> bool {
    let Err(err) = result else {
        return false;
    };
    match err {
        HttpClientError::ReqwestError(e) => {
            e.status() == Some(reqwest::StatusCode::TOO_MANY_REQUESTS)
                || (!e.is_timeout() && contains_rate_limit_phrase(&e.to_string()))
        }
        HttpClientError::JsonRpcError(e) => {
            // Infura returns code -32005 for rate limits.
            e.code == -32005 || contains_rate_limit_phrase(&e.message)
        }
        HttpClientError::SerdeJson { text, .. } => contains_rate_limit_phrase(text),
        #[allow(unreachable_patterns)]
        _ => false,
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl JsonRpcClient for MeteredEthHttpProvier {
    type Error = HttpClientError;

    async fn request<T: Serialize + Send + Sync + Debug, R: DeserializeOwned + Send>(
        &self,
        method: &str,
        params: T,
    ) -> Result<R, HttpClientError> {
        self.metrics
            .eth_rpc_queries
            .with_label_values(&[method])
            .inc();
        let _guard = self
            .metrics
            .eth_rpc_queries_latency
            .with_label_values(&[method])
            .start_timer();

        // Retry logic for rate limit errors with exponential backoff.
        // Acquire and release the semaphore permit per attempt so backoff sleeps never
        // occupy a permit, and each retry re-paces via `last_request_time`.
        const MAX_RETRIES: u32 = 3;
        let mut attempt = 0;
        let result = loop {
            let _permit = self
                .semaphore
                .acquire()
                .await
                .expect("Semaphore should never be closed");

            let mut last_request = self.last_request_time.lock().await;
            let now = Instant::now();
            let elapsed = now.saturating_duration_since(*last_request);
            if elapsed.as_millis() < MIN_REQUEST_DELAY_MS as u128 {
                let delay = Duration::from_millis(MIN_REQUEST_DELAY_MS) - elapsed;
                tokio::time::sleep(delay).await;
            }
            *last_request = Instant::now();
            drop(last_request);

            let res = self.inner.request(method, &params).await;
            drop(_permit);

            if attempt >= MAX_RETRIES || !is_rate_limit_error(&res) {
                break res;
            }

            // Exponential backoff: 1s, 2s, 4s
            let backoff_duration = Duration::from_secs(1 << attempt);
            tracing::warn!(
                "Rate limit error detected, retrying after {:?} (attempt {}/{})",
                backoff_duration,
                attempt + 1,
                MAX_RETRIES
            );
            tokio::time::sleep(backoff_duration).await;
            attempt += 1;
        };

        // Update ETH node connection status based on request result
        match &result {
            Ok(_) => self.metrics.eth_node_connected.set(1),
            Err(_) => self.metrics.eth_node_connected.set(0),
        }
        result
    }
}

impl MeteredEthHttpProvier {
    pub fn new(url: impl Into<Url>, metrics: Arc<BridgeMetrics>) -> Self {
        Self::with_request_timeout(url, metrics, DEFAULT_REQUEST_TIMEOUT)
    }

    pub fn with_request_timeout(
        url: impl Into<Url>,
        metrics: Arc<BridgeMetrics>,
        request_timeout: Duration,
    ) -> Self {
        assert!(
            !request_timeout.is_zero(),
            "ETH RPC request_timeout must be non-zero"
        );
        let connect_timeout = DEFAULT_CONNECT_TIMEOUT.min(request_timeout);
        let client = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .timeout(request_timeout)
            .tcp_keepalive(Some(DEFAULT_TCP_KEEPALIVE))
            .build()
            .expect("Failed to build reqwest client for ETH RPC provider");
        let inner = Http::new_with_client(url, client);
        Self {
            inner,
            metrics,
            semaphore: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_REQUESTS)),
            last_request_time: Arc::new(Mutex::new(
                Instant::now() - Duration::from_millis(MIN_REQUEST_DELAY_MS),
            )),
        }
    }
}

pub fn new_metered_eth_provider(
    url: &str,
    metrics: Arc<BridgeMetrics>,
) -> Result<Provider<MeteredEthHttpProvier>, ParseError> {
    let http_provider = MeteredEthHttpProvier::new(Url::parse(url)?, metrics);
    Ok(Provider::new(http_provider))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethers::providers::Middleware;
    use prometheus::Registry;

    #[tokio::test]
    async fn test_metered_eth_provider() {
        let metrics = Arc::new(BridgeMetrics::new(&Registry::new()));
        let provider = new_metered_eth_provider("http://localhost:9876", metrics.clone()).unwrap();

        assert_eq!(
            metrics
                .eth_rpc_queries
                .get_metric_with_label_values(&["eth_blockNumber"])
                .unwrap()
                .get(),
            0
        );
        assert_eq!(
            metrics
                .eth_rpc_queries_latency
                .get_metric_with_label_values(&["eth_blockNumber"])
                .unwrap()
                .get_sample_count(),
            0
        );

        provider.get_block_number().await.unwrap_err(); // the rpc cal will fail but we don't care

        assert_eq!(
            metrics
                .eth_rpc_queries
                .get_metric_with_label_values(&["eth_blockNumber"])
                .unwrap()
                .get(),
            1
        );
        assert_eq!(
            metrics
                .eth_rpc_queries_latency
                .get_metric_with_label_values(&["eth_blockNumber"])
                .unwrap()
                .get_sample_count(),
            1
        );
    }

    #[test]
    #[should_panic(expected = "request_timeout must be non-zero")]
    fn test_with_request_timeout_rejects_zero() {
        let metrics = Arc::new(BridgeMetrics::new(&Registry::new()));
        let url = Url::parse("http://localhost:9876").unwrap();
        let _ = MeteredEthHttpProvier::with_request_timeout(url, metrics, Duration::ZERO);
    }

    #[test]
    fn test_is_rate_limit_error_avoids_numeric_429_false_positives() {
        let non_limit_rpc = Err::<(), _>(HttpClientError::JsonRpcError(
            ethers::providers::JsonRpcError {
                code: -32000,
                message: "execution reverted near block 26664290 after 429ms".to_string(),
                data: None,
            },
        ));
        assert!(!is_rate_limit_error(&non_limit_rpc));

        let infura_limit = Err::<(), _>(HttpClientError::JsonRpcError(
            ethers::providers::JsonRpcError {
                code: -32005,
                message: "project ID request rate exceeded".to_string(),
                data: None,
            },
        ));
        assert!(is_rate_limit_error(&infura_limit));

        let phrase_limit = Err::<(), _>(HttpClientError::SerdeJson {
            err: serde_json::from_str::<serde_json::Value>("not-json").unwrap_err(),
            text: "Too Many Requests".to_string(),
        });
        assert!(is_rate_limit_error(&phrase_limit));
    }

    async fn read_http_request_body(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;

        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        let header_end = loop {
            let n = stream.read(&mut tmp).await.expect("read HTTP request");
            assert!(n > 0, "unexpected EOF reading HTTP headers");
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
            .expect("HTTP POST request must include Content-Length header");

        while buf.len() < header_end + content_length {
            let n = stream.read(&mut tmp).await.expect("read HTTP body");
            assert!(n > 0, "unexpected EOF reading HTTP body");
            buf.extend_from_slice(&tmp[..n]);
        }

        String::from_utf8(buf[header_end..header_end + content_length].to_vec())
            .expect("HTTP body must be valid UTF-8")
    }

    #[tokio::test]
    async fn test_metered_eth_provider_request_timeout_releases_semaphore() {
        use tokio::io::AsyncWriteExt;
        use tokio::sync::Notify;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let two_connected = Arc::new(Notify::new());
        let two_connected_srv = two_connected.clone();
        let third_body_read = Arc::new(Notify::new());
        let third_body_read_srv = third_body_read.clone();
        let allow_third_reply = Arc::new(Notify::new());
        let allow_third_reply_srv = allow_third_reply.clone();
        let shutdown = Arc::new(Notify::new());
        let shutdown_srv = shutdown.clone();

        let server = tokio::spawn(async move {
            let mut held_sockets = Vec::new();
            let mut accepted = 0usize;
            loop {
                tokio::select! {
                    _ = shutdown_srv.notified() => break,
                    res = listener.accept() => {
                        let Ok((mut stream, _)) = res else { break; };
                        accepted += 1;
                        if accepted <= 2 {
                            // Keep connections 1 and 2 open without replying to simulate hung RPC calls.
                            held_sockets.push(stream);
                            if accepted == 2 {
                                two_connected_srv.notify_one();
                            }
                        } else {
                            let body = read_http_request_body(&mut stream).await;
                            let parsed: serde_json::Value =
                                serde_json::from_str(&body).expect("valid JSON-RPC request body");
                            let id = parsed
                                .get("id")
                                .cloned()
                                .expect("JSON-RPC request must include id");
                            third_body_read_srv.notify_one();
                            allow_third_reply_srv.notified().await;
                            let resp_body = format!(
                                r#"{{"jsonrpc":"2.0","id":{},"result":"0x2a"}}"#,
                                id
                            );
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                resp_body.len(),
                                resp_body
                            );
                            stream.write_all(resp.as_bytes()).await.unwrap();
                            let _ = stream.shutdown().await;
                            break;
                        }
                    }
                }
            }
        });

        let metrics = Arc::new(BridgeMetrics::new(&Registry::new()));
        let url = Url::parse(&format!("http://{}", addr)).unwrap();
        // 4s gives generous headroom over MIN_REQUEST_DELAY_MS (2s) so calls 1 and 2 genuinely
        // occupy both semaphore permits simultaneously.
        let raw_provider = MeteredEthHttpProvier::with_request_timeout(
            url,
            metrics.clone(),
            Duration::from_secs(4),
        );
        let provider = Provider::new(raw_provider.clone());

        let p1 = provider.clone();
        let h1 = tokio::spawn(async move { p1.get_block_number().await });
        let p2 = provider.clone();
        let h2 = tokio::spawn(async move { p2.get_block_number().await });

        // Wait until both hung requests hold their semaphore permits.
        tokio::time::timeout(Duration::from_secs(6), two_connected.notified())
            .await
            .expect("first two requests should connect and saturate semaphore");
        assert_eq!(
            raw_provider.semaphore.available_permits(),
            0,
            "both semaphore permits must be held before spawning call 3"
        );

        // Call 3 must block on the saturated semaphore, then proceed once call 1 times out.
        let p3 = provider.clone();
        let h3 = tokio::spawn(async move { p3.get_block_number().await });

        tokio::time::timeout(Duration::from_secs(10), third_body_read.notified())
            .await
            .expect("third request should connect after a timed-out request releases its permit");

        let err1 = h1.await.unwrap().unwrap_err();
        assert!(
            matches!(err1, ethers::providers::ProviderError::HTTPError(ref re) if re.is_timeout()),
            "expected reqwest timeout error for call 1, got: {:?}",
            err1
        );
        let err2 = h2.await.unwrap().unwrap_err();
        assert!(
            matches!(err2, ethers::providers::ProviderError::HTTPError(ref re) if re.is_timeout()),
            "expected reqwest timeout error for call 2, got: {:?}",
            err2
        );

        // Reply only after both hung calls have recorded their failures so eth_node_connected reflects recovery.
        allow_third_reply.notify_one();
        let block = h3.await.unwrap().expect("third request should succeed");
        assert_eq!(block.as_u64(), 42);
        assert_eq!(metrics.eth_node_connected.get(), 1);
        assert_eq!(
            raw_provider.semaphore.available_permits(),
            MAX_CONCURRENT_REQUESTS
        );

        shutdown.notify_one();
        let _ = server.await;
    }
}
