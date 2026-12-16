//! `dispatchd bench`: engine throughput at increasing traffic, and the
//! end-to-end path from a frame arriving to WebSocket clients receiving it.

use std::time::{Duration, Instant};

use dispatch_core::engine::{EngineConfig, HazardIndex, evaluate};
use dispatch_core::geo::Polygon;
use dispatch_core::{
    Aircraft, Hazard, HazardKind, HazardSource, LatLon, Pirep, Severity, Timestamp,
};
use futures::StreamExt;

use crate::frame::{Arrived, Frame};
use crate::store::{Clock, Mode, Store};

/// A small deterministic PRNG so runs are comparable.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
    fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.next()
    }
}

const NOW: Timestamp = 1_800_000_000;

pub fn synthetic_traffic(n: usize, seed: u64) -> Vec<Aircraft> {
    let mut r = Lcg(seed);
    (0..n)
        .map(|i| Aircraft {
            hex: format!("{:06x}", 0xa0_0000 + i),
            callsign: Some(format!("TST{i}")),
            registration: None,
            type_code: Some("B738".into()),
            pos: LatLon::new(r.range(25.0, 49.0), r.range(-124.0, -67.0)),
            alt_ft: Some((r.range(50.0, 410.0) as i32) * 100),
            on_ground: false,
            gs_kt: Some(r.range(250.0, 520.0)),
            track_deg: Some(r.range(0.0, 360.0)),
            vrate_fpm: Some(if r.next() < 0.2 {
                r.range(-2500.0, 2500.0)
            } else {
                0.0
            }),
            selected_alt_ft: None,
            squawk: None,
            seen_at: NOW - 3,
            source: "bench".into(),
        })
        .collect()
}

pub fn synthetic_weather(hazards: usize, pireps: usize, seed: u64) -> (Vec<Hazard>, Vec<Pirep>) {
    synthetic_weather_sized(hazards, pireps, seed, (0.5, 4.0))
}

/// `size` is the range of half-widths in degrees of longitude.
pub fn synthetic_weather_sized(
    hazards: usize,
    pireps: usize,
    seed: u64,
    size: (f64, f64),
) -> (Vec<Hazard>, Vec<Pirep>) {
    let mut r = Lcg(seed);
    let kinds = [
        HazardKind::Turbulence,
        HazardKind::Icing,
        HazardKind::Convective,
        HazardKind::Turbulence,
    ];
    let hz = (0..hazards)
        .map(|i| {
            let c = LatLon::new(r.range(26.0, 48.0), r.range(-122.0, -70.0));
            let w = r.range(size.0, size.1);
            let h = w * r.range(0.5, 0.9);
            let ring: Vec<LatLon> = (0..8)
                .map(|k| {
                    let a = f64::from(k) / 8.0 * std::f64::consts::TAU;
                    let j = r.range(0.7, 1.0);
                    LatLon::new(c.lat + h * a.sin() * j, c.lon + w * a.cos() * j)
                })
                .collect();
            let floor = (r.range(0.0, 300.0) as i32) * 100;
            Hazard {
                id: format!("bench-{i}"),
                source: HazardSource::GAirmet,
                kind: kinds[i % kinds.len()],
                severity: if r.next() < 0.2 {
                    Severity::Severe
                } else {
                    Severity::Moderate
                },
                floor_ft: floor,
                ceiling_ft: floor + 10_000,
                area: Polygon::new(ring).expect("synthetic ring is valid"),
                valid_from: NOW - 3600,
                valid_to: NOW + 3 * 3600,
                label: format!("BENCH {i}"),
                raw: None,
            }
        })
        .collect();
    let pr = (0..pireps)
        .map(|i| Pirep {
            id: format!("p{i}"),
            pos: LatLon::new(r.range(26.0, 48.0), r.range(-122.0, -70.0)),
            alt_ft: Some((r.range(100.0, 400.0) as i32) * 100),
            obs_time: NOW - (r.range(0.0, 80.0) as i64) * 60,
            aircraft_type: Some("A320".into()),
            turbulence: if r.next() < 0.6 {
                Some(Severity::Moderate)
            } else {
                None
            },
            icing: if r.next() < 0.2 {
                Some(Severity::Moderate)
            } else {
                None
            },
            urgent: false,
            raw: String::new(),
        })
        .collect();
    (hz, pr)
}

fn pct(mut v: Vec<f64>, p: f64) -> f64 {
    v.sort_by(f64::total_cmp);
    v[((v.len() as f64 - 1.0) * p).round() as usize]
}

pub async fn run(sizes: &[usize], iterations: usize, ws_clients: usize) -> anyhow::Result<()> {
    let cfg = EngineConfig::default();
    let (hz, pr) = synthetic_weather(400, 600, 7);
    let idx = HazardIndex::build(hz, pr);
    println!(
        "## Engine pass under stress\n\n{} cores. Dense synthetic weather: 400 large hazard areas and 600 PIREPs, about two \
         alerts per flight, far more than a real day. 30-minute projection at 1-minute steps.\n",
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
    );
    println!("| flights | alerts | p50 ms | p99 ms | flights/s |");
    println!("|---:|---:|---:|---:|---:|");
    for &n in sizes {
        let traffic = synthetic_traffic(n, 42);
        let mut samples = Vec::with_capacity(iterations);
        let mut alerts = 0;
        for _ in 0..iterations {
            let t = Instant::now();
            alerts = evaluate(&traffic, &idx, NOW, &cfg).len();
            samples.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        let p50 = pct(samples.clone(), 0.5);
        println!(
            "| {n} | {alerts} | {p50:.2} | {:.2} | {:.0} |",
            pct(samples, 0.99),
            n as f64 / (p50 / 1000.0)
        );
    }

    // End to end: frames into a real server running the real engine loop,
    // out through real sockets, at a realistic weather load.
    let store = Store::new(Clock::System, Mode::Live, cfg.clone(), 256);
    let stop = tokio_util::sync::CancellationToken::new();
    let state = crate::api::AppState {
        app: crate::ops::App {
            store: store.clone(),
            live: None,
        },
        max_ws_clients: ws_clients + 10,
        stop: stop.clone(),
        metrics: None,
    };
    let app = crate::api::router(state, &[], None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(axum::serve(listener, app).into_future());
    tokio::spawn(crate::pipeline::engine_loop(
        store.clone(),
        Duration::from_secs(5),
        Duration::from_millis(25),
        stop.clone(),
    ));

    let (areas_n, pireps_n) = (150, 400);
    let (hz, pr) = synthetic_weather_sized(areas_n, pireps_n, 9, (0.3, 1.6));
    let now = Clock::System.now();
    let hz: Vec<Hazard> = hz
        .into_iter()
        .map(|mut h| {
            h.valid_from = now - 3600;
            h.valid_to = now + 3 * 3600;
            h
        })
        .collect();
    store.apply(Arrived::now(Frame::Hazards {
        t: now,
        feed: "airsigmet".into(),
        hazards: hz,
    }));
    store.apply(Arrived::now(Frame::Pireps {
        t: now,
        pireps: pr
            .into_iter()
            .map(|mut p| {
                p.obs_time = now - 600;
                p
            })
            .collect(),
    }));

    let (lat_tx, mut lat_rx) = tokio::sync::mpsc::unbounded_channel::<(f64, usize)>();
    for _ in 0..ws_clients {
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await?;
        let tx = lat_tx.clone();
        tokio::spawn(async move {
            let (_, mut read) = ws.split();
            while let Some(Ok(msg)) = read.next().await {
                if let tokio_tungstenite::tungstenite::Message::Text(t) = msg
                    && t.starts_with("{\"type\":\"traffic\"")
                    && let Some(sent) = t
                        .split("\"sent_ms\":")
                        .nth(1)
                        .and_then(|s| s.split([',', '}']).next())
                        .and_then(|s| s.parse::<f64>().ok())
                {
                    let _ = tx.send((now_ms() - sent, t.len()));
                }
            }
        });
    }

    let flights_n = 5_000;
    let traffic = synthetic_traffic(flights_n, 11);
    let areas = 16;
    let per = traffic.len() / areas;
    let rounds = 8;
    let gap = Duration::from_millis(250);
    // Warm-up round: every flight is new, so it's one big keyframe-sized delta.
    for round in 0..=rounds {
        for a in 0..areas {
            let mut chunk: Vec<Aircraft> = traffic[a * per..(a + 1) * per].to_vec();
            let t = Clock::System.now();
            for c in &mut chunk {
                c.seen_at = t;
            }
            store.apply(Arrived::now(Frame::Traffic {
                t,
                area: format!("a{a}"),
                provider: "bench".into(),
                fallback: false,
                aircraft: chunk,
            }));
            tokio::time::sleep(gap).await;
        }
        if round == 0 {
            tokio::time::sleep(Duration::from_millis(300)).await;
            while lat_rx.try_recv().is_ok() {}
            store.reset_latency();
        }
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut fanout = Vec::new();
    let mut bytes = Vec::new();
    while let Ok((ms, len)) = lat_rx.try_recv() {
        fanout.push(ms);
        bytes.push(len as f64);
    }
    stop.cancel();
    let lat = store.latency();
    let alerts_now = store.view().alerts.len();
    println!(
        "\n## Frame to socket\n\n{flights_n} flights in {areas} area frames per round, one frame every {} ms, {rounds} rounds, \
         {areas_n} hazard areas, {pireps_n} PIREPs ({alerts_now} active alerts at the end), {ws_clients} WebSocket clients on loopback. The engine loop debounces \
         new data by 25 ms to batch bursts. Latency windows reset after a warm-up round.\n",
        gap.as_millis()
    );
    println!("| stage | p50 ms | p99 ms |");
    println!("|---|---:|---:|");
    println!(
        "| full engine pass (every flight) | {:.2} | {:.2} |",
        lat.engine_cycle_ms.p50, lat.engine_cycle_ms.p99
    );
    println!(
        "| incremental pass (flights one frame moved) | {:.2} | {:.2} |",
        lat.delta_cycle_ms.p50, lat.delta_cycle_ms.p99
    );
    println!(
        "| frame arrives to update published | {:.2} | {:.2} |",
        lat.ingest_to_publish_ms.p50, lat.ingest_to_publish_ms.p99
    );
    if !fanout.is_empty() {
        println!(
            "| published to received, per client | {:.2} | {:.2} |",
            pct(fanout.clone(), 0.5),
            pct(fanout.clone(), 0.99)
        );
        println!(
            "\n{} deliveries measured; median traffic message {:.0} KB.",
            fanout.len(),
            pct(bytes, 0.5) / 1024.0
        );
    }
    Ok(())
}

pub fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}
