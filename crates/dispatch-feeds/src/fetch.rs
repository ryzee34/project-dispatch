//! HTTP fetching with per-endpoint breakers, shared rate limits and retries.

use std::sync::Arc;
use std::time::Duration;

use reqwest::StatusCode;
use tokio::time::Instant;

use crate::resilience::{Backoff, BreakerSnapshot, CircuitBreaker, TokenBucket};

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("circuit open for {0}")]
    CircuitOpen(String),
    #[error("rate limit budget exhausted for {0}")]
    RateLimited(String),
    #[error("{endpoint}: HTTP {status}")]
    Status { endpoint: String, status: u16 },
    #[error("{endpoint}: {message}")]
    Transport { endpoint: String, message: String },
    #[error("{endpoint}: response over {limit} bytes")]
    TooLarge { endpoint: String, limit: usize },
}

impl FetchError {
    /// Worth another attempt within the same poll?
    pub fn retryable(&self) -> bool {
        match self {
            Self::Status { status, .. } => *status == 429 || *status >= 500,
            Self::Transport { .. } => true,
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct HttpConfig {
    pub user_agent: String,
    pub timeout: Duration,
    pub connect_timeout: Duration,
    /// Attempts per fetch, including the first.
    pub max_attempts: u32,
    pub backoff: Backoff,
    pub max_body_bytes: usize,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            user_agent: concat!(
                "project-dispatch/",
                env!("CARGO_PKG_VERSION"),
                " (+https://github.com/ryzee34/project-dispatch)"
            )
            .to_string(),
            timeout: Duration::from_secs(15),
            connect_timeout: Duration::from_secs(5),
            max_attempts: 3,
            backoff: Backoff::default(),
            max_body_bytes: 32 * 1024 * 1024,
        }
    }
}

#[derive(Clone)]
pub struct Http {
    client: reqwest::Client,
    cfg: HttpConfig,
}

impl Http {
    pub fn new(cfg: HttpConfig) -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .user_agent(cfg.user_agent.clone())
            .timeout(cfg.timeout)
            .connect_timeout(cfg.connect_timeout)
            .pool_idle_timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self { client, cfg })
    }

    pub fn config(&self) -> &HttpConfig {
        &self.cfg
    }
}

/// The result of one successful fetch.
#[derive(Debug)]
pub struct Fetched {
    pub body: Vec<u8>,
    pub attempts: u32,
    pub elapsed: Duration,
}

/// One upstream endpoint: its own breaker, and a token bucket shared with the
/// other endpoints on the same host.
pub struct Endpoint {
    pub name: String,
    pub breaker: CircuitBreaker,
    pub bucket: Arc<TokenBucket>,
    /// How long a request may wait for a rate-limit token before giving up.
    pub max_queue: Duration,
}

impl Endpoint {
    pub fn new(name: impl Into<String>, bucket: Arc<TokenBucket>) -> Self {
        Self {
            name: name.into(),
            breaker: CircuitBreaker::new(3, Duration::from_secs(30), Duration::from_secs(600)),
            bucket,
            max_queue: Duration::from_secs(10),
        }
    }

    pub fn health(&self) -> BreakerSnapshot {
        self.breaker.snapshot()
    }

    /// GETs `url` with retries. The breaker sees one outcome per call, not
    /// per attempt, so a single slow poll can't trip it on its own.
    pub async fn get(&self, http: &Http, url: &str) -> Result<Fetched, FetchError> {
        if !self.breaker.allow() {
            return Err(FetchError::CircuitOpen(self.name.clone()));
        }
        let started = Instant::now();
        let mut attempt = 0;
        let result = loop {
            if !self.bucket.acquire(self.max_queue).await {
                break Err(FetchError::RateLimited(self.name.clone()));
            }
            attempt += 1;
            match self.once(http, url).await {
                Ok(body) => {
                    break Ok(Fetched {
                        body,
                        attempts: attempt,
                        elapsed: started.elapsed(),
                    });
                }
                Err(e) if e.0.retryable() && attempt < http.cfg.max_attempts => {
                    let wait = e.1.unwrap_or_else(|| http.cfg.backoff.delay(attempt - 1));
                    tracing::debug!(endpoint = %self.name, attempt, ?wait, error = %e.0, "retrying");
                    tokio::time::sleep(wait).await;
                }
                Err(e) => break Err(e.0),
            }
        };
        match &result {
            Ok(_) => self.breaker.on_success(),
            // Our own rate limiter saying no is not the upstream's fault.
            Err(FetchError::RateLimited(_)) => {}
            Err(_) => self.breaker.on_failure(),
        }
        result
    }

    /// One attempt. On failure, also returns a server-requested wait (Retry-After).
    async fn once(
        &self,
        http: &Http,
        url: &str,
    ) -> Result<Vec<u8>, (FetchError, Option<Duration>)> {
        let transport = |e: reqwest::Error| {
            (
                FetchError::Transport {
                    endpoint: self.name.clone(),
                    message: without_url(&e),
                },
                None,
            )
        };
        let resp = http.client.get(url).send().await.map_err(transport)?;
        let status = resp.status();
        if !status.is_success() {
            let retry_after = (status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error())
                .then(|| {
                    resp.headers()
                        .get(reqwest::header::RETRY_AFTER)?
                        .to_str()
                        .ok()?
                        .parse::<u64>()
                        .ok()
                })
                .flatten()
                .map(|s| Duration::from_secs(s.min(30)));
            return Err((
                FetchError::Status {
                    endpoint: self.name.clone(),
                    status: status.as_u16(),
                },
                retry_after,
            ));
        }
        if resp
            .content_length()
            .is_some_and(|n| n as usize > http.cfg.max_body_bytes)
        {
            return Err((
                FetchError::TooLarge {
                    endpoint: self.name.clone(),
                    limit: http.cfg.max_body_bytes,
                },
                None,
            ));
        }
        let body = resp.bytes().await.map_err(transport)?;
        if body.len() > http.cfg.max_body_bytes {
            return Err((
                FetchError::TooLarge {
                    endpoint: self.name.clone(),
                    limit: http.cfg.max_body_bytes,
                },
                None,
            ));
        }
        Ok(body.to_vec())
    }
}

/// reqwest errors embed the URL; keep logs and health output short.
fn without_url(e: &reqwest::Error) -> String {
    let kind = if e.is_timeout() {
        "timeout"
    } else if e.is_connect() {
        "connect failed"
    } else if e.is_body() || e.is_decode() {
        "body read failed"
    } else {
        "request failed"
    };
    kind.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn fast_http() -> Http {
        Http::new(HttpConfig {
            backoff: Backoff {
                base: Duration::from_millis(1),
                cap: Duration::from_millis(5),
            },
            timeout: Duration::from_millis(500),
            ..HttpConfig::default()
        })
        .unwrap()
    }

    fn endpoint() -> Endpoint {
        Endpoint::new("test", Arc::new(TokenBucket::new(100, 100.0)))
    }

    #[tokio::test]
    async fn retries_5xx_then_succeeds() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/x"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/x"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&server)
            .await;
        let f = endpoint()
            .get(&fast_http(), &format!("{}/x", server.uri()))
            .await
            .unwrap();
        assert_eq!(f.body, b"ok");
        assert_eq!(f.attempts, 3);
    }

    #[tokio::test]
    async fn does_not_retry_404_and_opens_breaker() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .expect(3)
            .mount(&server)
            .await;
        let ep = endpoint();
        let http = fast_http();
        let url = format!("{}/missing", server.uri());
        for _ in 0..3 {
            let e = ep.get(&http, &url).await.unwrap_err();
            assert!(matches!(e, FetchError::Status { status: 404, .. }));
        }
        assert!(
            matches!(ep.get(&http, &url).await, Err(FetchError::CircuitOpen(_))),
            "4th call never leaves"
        );
    }

    #[tokio::test]
    async fn timeouts_are_transport_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(2)))
            .mount(&server)
            .await;
        let e = endpoint()
            .get(&fast_http(), &server.uri())
            .await
            .unwrap_err();
        assert!(
            matches!(&e, FetchError::Transport { message, .. } if message == "timeout"),
            "{e}"
        );
    }
}
