//! Live pollers. Each feed runs on its own schedule and pushes frames into a
//! bounded channel; if the applier falls behind, pollers wait on `send`
//! instead of piling frames up in memory.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use dispatch_core::geo::BBox;
use dispatch_feeds::fetch::Http;
use dispatch_feeds::sources::{AdsbSource, Area, AwcSource, ProviderConfig};
use dispatch_feeds::{Parsed, awc};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use crate::frame::{Arrived, Frame};
use crate::store::{Store, Success};

#[derive(Clone, Debug)]
pub struct LiveConfig {
    pub areas: Vec<Area>,
    /// Every area is refreshed once per cycle; requests are spread evenly.
    pub adsb_cycle: Duration,
    pub providers: Vec<ProviderConfig>,
    pub awc_base: String,
    pub airsigmet_every: Duration,
    pub gairmet_every: Duration,
    pub pirep_every: Duration,
    pub metar_every: Duration,
    pub metar_stations: Vec<String>,
    pub pirep_bbox: BBox,
    /// Save the first raw response of each feed here (fixture capture).
    pub raw_dir: Option<PathBuf>,
}

pub fn spawn(
    cfg: LiveConfig,
    http: Http,
    store: Arc<Store>,
    tx: mpsc::Sender<Arrived>,
    stop: CancellationToken,
) -> Vec<JoinHandle<()>> {
    let adsb = Arc::new(AdsbSource::new(cfg.providers.clone()));
    let awc = Arc::new(AwcSource::new(cfg.awc_base.clone()));
    let cfg = Arc::new(cfg);
    store
        .health
        .register("adsb", cfg.adsb_cycle.as_secs().max(1));
    store
        .health
        .register("awc.airsigmet", cfg.airsigmet_every.as_secs());
    store
        .health
        .register("awc.gairmet", cfg.gairmet_every.as_secs());
    store
        .health
        .register("awc.pirep", cfg.pirep_every.as_secs());
    store
        .health
        .register("awc.metar", cfg.metar_every.as_secs());

    let mut tasks = vec![tokio::spawn(adsb_loop(
        cfg.clone(),
        http.clone(),
        adsb,
        store.clone(),
        tx.clone(),
        stop.clone(),
    ))];
    for product in [
        Product::AirSigmet,
        Product::GAirmet,
        Product::Pirep,
        Product::Metar,
    ] {
        tasks.push(tokio::spawn(awc_loop(
            product,
            cfg.clone(),
            http.clone(),
            awc.clone(),
            store.clone(),
            tx.clone(),
            stop.clone(),
        )));
    }
    tasks
}

fn save_raw(dir: &Option<PathBuf>, name: &str, body: &[u8]) {
    let Some(dir) = dir else { return };
    let path = dir.join(format!("{name}.json"));
    if path.exists() {
        return;
    }
    if let Err(e) = std::fs::create_dir_all(dir).and_then(|_| std::fs::write(&path, body)) {
        tracing::warn!(error = %e, path = %path.display(), "could not save raw sample");
    }
}

async fn adsb_loop(
    cfg: Arc<LiveConfig>,
    http: Http,
    src: Arc<AdsbSource>,
    store: Arc<Store>,
    tx: mpsc::Sender<Arrived>,
    stop: CancellationToken,
) {
    if cfg.areas.is_empty() {
        return;
    }
    let spacing = cfg.adsb_cycle / cfg.areas.len() as u32;
    let mut tick = tokio::time::interval(spacing.max(Duration::from_millis(200)));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut failures_this_cycle = 0usize;
    for (i, area) in cfg.areas.iter().cycle().enumerate() {
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tick.tick() => {}
        }
        let now = store.clock.now();
        match src.fetch(&http, area, now).await {
            Ok(f) => {
                metrics::counter!("dispatch_feed_fetch_total", "feed" => "adsb", "provider" => f.provider.clone(), "outcome" => "ok").increment(1);
                metrics::histogram!("dispatch_feed_fetch_seconds", "feed" => "adsb")
                    .record(f.elapsed.as_secs_f64());
                save_raw(&cfg.raw_dir, &format!("adsb-{}", f.provider), &f.raw);
                store.health.success(
                    "adsb",
                    now,
                    Success {
                        records: f.aircraft.items.len(),
                        skipped: f.aircraft.skipped,
                        latency_ms: f.elapsed.as_millis() as u64,
                        provider: &f.provider,
                        fallback: f.fallback,
                    },
                );
                let frame = Frame::Traffic {
                    t: now,
                    area: area.name.clone(),
                    provider: f.provider,
                    fallback: f.fallback,
                    aircraft: f.aircraft.items,
                };
                if tx.send(Arrived::now(frame)).await.is_err() {
                    return;
                }
            }
            Err(e) => {
                failures_this_cycle += 1;
                metrics::counter!("dispatch_feed_fetch_total", "feed" => "adsb", "provider" => "none", "outcome" => "error").increment(1);
                tracing::warn!(area = %area.name, error = %e, "ADS-B area fetch failed on every provider");
                store
                    .health
                    .failure("adsb", now, format!("{}: {e}", area.name));
            }
        }
        if (i + 1) % cfg.areas.len() == 0 {
            if failures_this_cycle > 0 {
                tracing::info!(
                    failed = failures_this_cycle,
                    areas = cfg.areas.len(),
                    "ADS-B cycle finished with gaps"
                );
            }
            failures_this_cycle = 0;
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Product {
    AirSigmet,
    GAirmet,
    Pirep,
    Metar,
}

impl Product {
    fn name(self) -> &'static str {
        match self {
            Self::AirSigmet => "awc.airsigmet",
            Self::GAirmet => "awc.gairmet",
            Self::Pirep => "awc.pirep",
            Self::Metar => "awc.metar",
        }
    }
}

fn counts<T>(p: &Parsed<T>) -> (usize, usize) {
    (p.items.len(), p.skipped)
}

async fn awc_loop(
    product: Product,
    cfg: Arc<LiveConfig>,
    http: Http,
    awc: Arc<AwcSource>,
    store: Arc<Store>,
    tx: mpsc::Sender<Arrived>,
    stop: CancellationToken,
) {
    let (every, endpoint, url) = match product {
        Product::AirSigmet => (cfg.airsigmet_every, &awc.airsigmet, awc.airsigmet_url()),
        Product::GAirmet => (cfg.gairmet_every, &awc.gairmet, awc.gairmet_url()),
        Product::Pirep => (
            cfg.pirep_every,
            &awc.pirep,
            awc.pirep_url(cfg.pirep_bbox, 1.5),
        ),
        Product::Metar => {
            let ids: Vec<&str> = cfg.metar_stations.iter().map(String::as_str).collect();
            (cfg.metar_every, &awc.metar, awc.metar_url(&ids))
        }
    };
    let name = product.name();
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tick.tick() => {}
        }
        let now = store.clock.now();
        let fetched = match awc.get(&http, endpoint, &url).await {
            Ok(f) => f,
            Err(e) => {
                metrics::counter!("dispatch_feed_fetch_total", "feed" => name, "provider" => "awc", "outcome" => "error").increment(1);
                tracing::warn!(feed = name, error = %e, "fetch failed; keeping the last good data");
                store.health.failure(name, now, e.to_string());
                continue;
            }
        };
        save_raw(&cfg.raw_dir, name, &fetched.body);
        metrics::histogram!("dispatch_feed_fetch_seconds", "feed" => name)
            .record(fetched.elapsed.as_secs_f64());
        let parsed = match product {
            Product::AirSigmet => awc::parse_airsigmet(&fetched.body).map(|p| {
                (
                    counts(&p),
                    Frame::Hazards {
                        t: now,
                        feed: "airsigmet".into(),
                        hazards: p.items,
                    },
                )
            }),
            Product::GAirmet => awc::parse_gairmet(&fetched.body).map(|p| {
                (
                    counts(&p),
                    Frame::Hazards {
                        t: now,
                        feed: "gairmet".into(),
                        hazards: p.items,
                    },
                )
            }),
            Product::Pirep => awc::parse_pireps(&fetched.body).map(|p| {
                (
                    counts(&p),
                    Frame::Pireps {
                        t: now,
                        pireps: p.items,
                    },
                )
            }),
            Product::Metar => awc::parse_metars(&fetched.body).map(|p| {
                (
                    counts(&p),
                    Frame::Metars {
                        t: now,
                        metars: p.items,
                    },
                )
            }),
        };
        match parsed {
            Ok(((n, skipped), frame)) => {
                metrics::counter!("dispatch_feed_fetch_total", "feed" => name, "provider" => "awc", "outcome" => "ok").increment(1);
                metrics::gauge!("dispatch_feed_records", "feed" => name).set(n as f64);
                if skipped > 0 {
                    tracing::debug!(feed = name, skipped, "records skipped by the parser");
                }
                store.health.success(
                    name,
                    now,
                    Success {
                        records: n,
                        skipped,
                        latency_ms: fetched.elapsed.as_millis() as u64,
                        provider: "aviationweather.gov",
                        fallback: false,
                    },
                );
                if tx.send(Arrived::now(frame)).await.is_err() {
                    return;
                }
            }
            Err(e) => {
                // The upstream answered, but not with something we can use.
                // Keep serving the last good set; its validity times still apply.
                metrics::counter!("dispatch_feed_fetch_total", "feed" => name, "provider" => "awc", "outcome" => "parse_error").increment(1);
                tracing::warn!(feed = name, error = %e, "unparseable response; keeping the last good data");
                store.health.failure(name, now, format!("parse: {e}"));
            }
        }
    }
}

/// Hub airports whose METARs are kept warm.
pub const HUB_STATIONS: &[&str] = &[
    "KATL", "KBOS", "KBWI", "KCLT", "KDCA", "KDEN", "KDFW", "KDTW", "KEWR", "KFLL", "KHNL", "KIAD",
    "KIAH", "KJFK", "KLAS", "KLAX", "KLGA", "KMCO", "KMDW", "KMIA", "KMSP", "KORD", "KPDX", "KPHL",
    "KPHX", "KSAN", "KSEA", "KSFO", "KSLC", "KTPA", "KMCI", "KSTL", "KBNA", "KAUS", "KMSY", "KRDU",
    "KSMF", "KSJC", "KANC", "PANC",
];

/// Watch circles covering most US airline traffic. Overlaps are deduplicated
/// by ICAO address downstream.
pub fn default_areas() -> Vec<Area> {
    use dispatch_core::LatLon;
    let a = |name: &str, lat: f64, lon: f64, r: f64| Area {
        name: name.into(),
        center: LatLon::new(lat, lon),
        radius_nm: r,
    };
    vec![
        a("Seattle", 47.0, -122.3, 200.0),
        a("Bay Area", 37.6, -121.8, 200.0),
        a("Los Angeles", 34.0, -117.6, 200.0),
        a("Desert SW", 34.8, -112.6, 220.0),
        a("Salt Lake", 40.8, -111.9, 220.0),
        a("Denver", 39.6, -104.7, 250.0),
        a("Texas North", 32.9, -97.0, 250.0),
        a("Texas Gulf", 29.8, -95.0, 220.0),
        a("Plains", 38.6, -96.0, 250.0),
        a("Twin Cities", 44.9, -93.2, 220.0),
        a("Chicago", 41.9, -87.9, 250.0),
        a("Ohio Valley", 39.0, -84.0, 220.0),
        a("Atlanta", 33.6, -84.4, 250.0),
        a("Florida", 27.5, -81.5, 220.0),
        a("Mid-Atlantic", 38.6, -77.0, 220.0),
        a("New York", 41.0, -73.8, 250.0),
    ]
}
