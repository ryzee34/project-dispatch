//! The concrete upstreams: ADS-B providers with failover, and the AWC Data API.

use std::sync::Arc;
use std::time::Duration;

use dispatch_core::{Aircraft, LatLon};
use serde::{Deserialize, Serialize};

use crate::fetch::{Endpoint, FetchError, Http};
use crate::resilience::{BreakerSnapshot, TokenBucket};
use crate::{ParseError, Parsed, adsb};

/// A circle to watch, at most 250 nm across (the providers' limit).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Area {
    pub name: String,
    pub center: LatLon,
    pub radius_nm: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// readsb v2 JSON at `{base}/v2/point/{lat}/{lon}/{radius}`.
    Readsb,
    /// OpenSky `{base}/api/states/all?lamin=..`.
    OpenSky,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub name: String,
    pub kind: ProviderKind,
    pub base_url: String,
    /// Sustained requests per second this provider allows.
    pub per_sec: f64,
    pub burst: u32,
}

impl ProviderConfig {
    /// The default chain: adsb.lol (no published limit; we stay polite), then
    /// airplanes.live (1 request/second, non-commercial), then OpenSky
    /// (anonymous credits are scarce, so it's the last resort).
    pub fn defaults() -> Vec<Self> {
        vec![
            Self {
                name: "adsb.lol".into(),
                kind: ProviderKind::Readsb,
                base_url: "https://api.adsb.lol".into(),
                per_sec: 1.0,
                burst: 2,
            },
            Self {
                name: "airplanes.live".into(),
                kind: ProviderKind::Readsb,
                base_url: "https://api.airplanes.live".into(),
                per_sec: 0.5,
                burst: 1,
            },
            Self {
                name: "opensky".into(),
                kind: ProviderKind::OpenSky,
                base_url: "https://opensky-network.org".into(),
                per_sec: 0.05,
                burst: 1,
            },
        ]
    }
}

struct Provider {
    cfg: ProviderConfig,
    endpoint: Endpoint,
}

#[derive(Debug)]
pub struct AreaFetch {
    pub aircraft: Parsed<Aircraft>,
    pub provider: String,
    /// True when the primary provider was skipped or failed.
    pub fallback: bool,
    pub raw: Vec<u8>,
    pub elapsed: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    #[error("every provider failed: {0}")]
    AllFailed(String),
    #[error(transparent)]
    Parse(#[from] ParseError),
}

/// Tries each ADS-B provider in order until one answers with parseable data.
pub struct AdsbSource {
    providers: Vec<Provider>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProviderHealth {
    pub name: String,
    pub breaker: BreakerSnapshot,
}

impl AdsbSource {
    pub fn new(configs: Vec<ProviderConfig>) -> Self {
        let providers = configs
            .into_iter()
            .map(|cfg| {
                let bucket = Arc::new(TokenBucket::new(cfg.burst, cfg.per_sec));
                let mut endpoint = Endpoint::new(cfg.name.clone(), bucket);
                // Fail over fast: waiting 10 s for a token defeats the point.
                endpoint.max_queue = Duration::from_secs(3);
                Provider { endpoint, cfg }
            })
            .collect();
        Self { providers }
    }

    pub fn health(&self) -> Vec<ProviderHealth> {
        self.providers
            .iter()
            .map(|p| ProviderHealth {
                name: p.cfg.name.clone(),
                breaker: p.endpoint.health(),
            })
            .collect()
    }

    fn url(p: &ProviderConfig, area: &Area) -> String {
        let base = p.base_url.trim_end_matches('/');
        match p.kind {
            ProviderKind::Readsb => format!(
                "{base}/v2/point/{:.4}/{:.4}/{}",
                area.center.lat,
                area.center.lon,
                area.radius_nm.clamp(1.0, 250.0).round() as u32
            ),
            ProviderKind::OpenSky => {
                let b = dispatch_core::geo::BBox::of(&[area.center])
                    .expect("one point")
                    .expanded_nm(area.radius_nm);
                format!(
                    "{base}/api/states/all?lamin={:.3}&lomin={:.3}&lamax={:.3}&lomax={:.3}",
                    b.min_lat, b.min_lon, b.max_lat, b.max_lon
                )
            }
        }
    }

    pub async fn fetch(
        &self,
        http: &Http,
        area: &Area,
        now: i64,
    ) -> Result<AreaFetch, SourceError> {
        let mut errors = Vec::new();
        for (i, p) in self.providers.iter().enumerate() {
            let url = Self::url(&p.cfg, area);
            let fetched = match p.endpoint.get(http, &url).await {
                Ok(f) => f,
                Err(e) => {
                    errors.push(e.to_string());
                    continue;
                }
            };
            let parsed = match p.cfg.kind {
                ProviderKind::Readsb => adsb::parse_readsb(&fetched.body, &p.cfg.name, now),
                ProviderKind::OpenSky => adsb::parse_opensky(&fetched.body, now),
            };
            match parsed {
                Ok(mut aircraft) => {
                    // OpenSky answers a box; trim it back to the circle.
                    aircraft.items.retain(|a| {
                        dispatch_core::geo::distance_nm(a.pos, area.center) <= area.radius_nm + 1.0
                    });
                    return Ok(AreaFetch {
                        aircraft,
                        provider: p.cfg.name.clone(),
                        fallback: i > 0,
                        raw: fetched.body,
                        elapsed: fetched.elapsed,
                    });
                }
                Err(e) => {
                    // A 200 with garbage (an HTML error page, a rate-limit
                    // message) is a provider failure too.
                    p.endpoint.breaker.on_failure();
                    errors.push(format!("{}: {e}", p.cfg.name));
                }
            }
        }
        Err(SourceError::AllFailed(errors.join("; ")))
    }
}

/// Aviation Weather Center Data API products, each with its own breaker and
/// a host-wide budget well under the published 100 requests per minute.
pub struct AwcSource {
    base: String,
    pub airsigmet: Endpoint,
    pub gairmet: Endpoint,
    pub pirep: Endpoint,
    pub metar: Endpoint,
}

impl AwcSource {
    pub fn new(base: impl Into<String>) -> Self {
        let bucket = Arc::new(TokenBucket::new(5, 0.5));
        Self {
            base: base.into().trim_end_matches('/').to_string(),
            airsigmet: Endpoint::new("awc.airsigmet", bucket.clone()),
            gairmet: Endpoint::new("awc.gairmet", bucket.clone()),
            pirep: Endpoint::new("awc.pirep", bucket.clone()),
            metar: Endpoint::new("awc.metar", bucket),
        }
    }

    pub fn airsigmet_url(&self) -> String {
        format!("{}/api/data/airsigmet?format=json", self.base)
    }

    pub fn gairmet_url(&self) -> String {
        format!("{}/api/data/gairmet?format=json", self.base)
    }

    /// PIREPs in a lat/lon box from the last `age_h` hours.
    pub fn pirep_url(&self, bbox: dispatch_core::geo::BBox, age_h: f64) -> String {
        format!(
            "{}/api/data/pirep?format=json&age={age_h}&bbox={:.1},{:.1},{:.1},{:.1}",
            self.base, bbox.min_lat, bbox.min_lon, bbox.max_lat, bbox.max_lon
        )
    }

    pub fn metar_url(&self, stations: &[&str]) -> String {
        format!(
            "{}/api/data/metar?format=json&ids={}",
            self.base,
            stations.join(",")
        )
    }

    pub fn health(&self) -> Vec<ProviderHealth> {
        [&self.airsigmet, &self.gairmet, &self.pirep, &self.metar]
            .into_iter()
            .map(|e| ProviderHealth {
                name: e.name.clone(),
                breaker: e.health(),
            })
            .collect()
    }

    pub async fn get(
        &self,
        http: &Http,
        endpoint: &Endpoint,
        url: &str,
    ) -> Result<crate::fetch::Fetched, FetchError> {
        endpoint.get(http, url).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::HttpConfig;
    use crate::resilience::Backoff;
    use wiremock::matchers::path_regex;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const BODY: &str = r#"{"ac":[{"hex":"a1","flight":"AAL1","alt_baro":30000,"lat":39.9,"lon":-104.8,"seen_pos":0,"gs":400,"track":10}],"now":1000000}"#;

    fn http() -> Http {
        Http::new(HttpConfig {
            backoff: Backoff {
                base: Duration::from_millis(1),
                cap: Duration::from_millis(2),
            },
            max_attempts: 2,
            ..HttpConfig::default()
        })
        .unwrap()
    }

    fn area() -> Area {
        Area {
            name: "DEN".into(),
            center: LatLon::new(39.86, -104.67),
            radius_nm: 100.0,
        }
    }

    fn providers(primary: &MockServer, secondary: &MockServer) -> Vec<ProviderConfig> {
        vec![
            ProviderConfig {
                name: "primary".into(),
                kind: ProviderKind::Readsb,
                base_url: primary.uri(),
                per_sec: 100.0,
                burst: 10,
            },
            ProviderConfig {
                name: "secondary".into(),
                kind: ProviderKind::Readsb,
                base_url: secondary.uri(),
                per_sec: 100.0,
                burst: 10,
            },
        ]
    }

    #[tokio::test]
    async fn uses_primary_when_healthy() {
        let (a, b) = (MockServer::start().await, MockServer::start().await);
        Mock::given(path_regex("^/v2/point/39.8600/-104.6700/100$"))
            .respond_with(ResponseTemplate::new(200).set_body_string(BODY))
            .mount(&a)
            .await;
        let src = AdsbSource::new(providers(&a, &b));
        let f = src.fetch(&http(), &area(), 0).await.unwrap();
        assert_eq!(f.provider, "primary");
        assert!(!f.fallback);
        assert_eq!(f.aircraft.items.len(), 1);
    }

    #[tokio::test]
    async fn fails_over_on_errors_and_on_garbage() {
        let (a, b) = (MockServer::start().await, MockServer::start().await);
        Mock::given(path_regex("^/v2/"))
            .respond_with(ResponseTemplate::new(502))
            .mount(&a)
            .await;
        Mock::given(path_regex("^/v2/"))
            .respond_with(ResponseTemplate::new(200).set_body_string(BODY))
            .mount(&b)
            .await;
        let src = AdsbSource::new(providers(&a, &b));
        let f = src.fetch(&http(), &area(), 0).await.unwrap();
        assert_eq!(f.provider, "secondary");
        assert!(f.fallback);

        let (c, d) = (MockServer::start().await, MockServer::start().await);
        Mock::given(path_regex("^/v2/"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>try later</html>"))
            .mount(&c)
            .await;
        Mock::given(path_regex("^/v2/"))
            .respond_with(ResponseTemplate::new(200).set_body_string(BODY))
            .mount(&d)
            .await;
        let f = AdsbSource::new(providers(&c, &d))
            .fetch(&http(), &area(), 0)
            .await
            .unwrap();
        assert_eq!(f.provider, "secondary");
    }

    #[tokio::test]
    async fn skips_open_breakers_without_calling() {
        let (a, b) = (MockServer::start().await, MockServer::start().await);
        // Each poll costs the primary at most 2 attempts until its breaker opens
        // after 3 failed polls; after that it gets no traffic at all.
        Mock::given(path_regex("^/v2/"))
            .respond_with(ResponseTemplate::new(500))
            .expect(6)
            .mount(&a)
            .await;
        Mock::given(path_regex("^/v2/"))
            .respond_with(ResponseTemplate::new(200).set_body_string(BODY))
            .mount(&b)
            .await;
        let src = AdsbSource::new(providers(&a, &b));
        for _ in 0..6 {
            assert_eq!(
                src.fetch(&http(), &area(), 0).await.unwrap().provider,
                "secondary"
            );
        }
        assert_eq!(
            src.health()[0].breaker.state,
            crate::resilience::BreakerState::Open
        );
    }

    #[tokio::test]
    async fn all_failed_lists_every_reason() {
        let (a, b) = (MockServer::start().await, MockServer::start().await);
        Mock::given(path_regex(".*"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&a)
            .await;
        Mock::given(path_regex(".*"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&b)
            .await;
        let err = AdsbSource::new(providers(&a, &b))
            .fetch(&http(), &area(), 0)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("503") && msg.contains("429"), "{msg}");
    }

    #[test]
    fn opensky_url_is_a_box_around_the_circle() {
        let p = &ProviderConfig::defaults()[2];
        let url = AdsbSource::url(p, &area());
        assert!(
            url.starts_with("https://opensky-network.org/api/states/all?lamin=38.193"),
            "{url}"
        );
    }
}
