//! The in-memory operational picture and the publish path.
//!
//! Writers (the frame applier) take short mutex sections on the raw maps.
//! Readers (REST, MCP, new WebSocket clients) never touch those locks: they
//! load the last published [`View`] from an `ArcSwap`, which is a single
//! atomic pointer read. Every outbound message is serialized once and fanned
//! out as an `Arc<str>`, so 200 clients cost one `serde_json` call, not 200.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use arc_swap::ArcSwap;
use dispatch_core::alerts::{ActiveAlert, AlertBook, AlertEvent};
use dispatch_core::engine::{self, Alert, EngineConfig, HazardIndex};
use dispatch_core::{Aircraft, Hazard, Metar, Pirep, Timestamp};
use serde::Serialize;
use tokio::sync::{Notify, broadcast};

use crate::frame::{Arrived, Frame};

/// Wall-clock time, or a virtual clock driven by a replay.
#[derive(Clone, Debug)]
pub enum Clock {
    System,
    Virtual(Arc<AtomicI64>),
}

impl Clock {
    pub fn now(&self) -> Timestamp {
        match self {
            Self::System => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
            Self::Virtual(t) => t.load(Ordering::Relaxed),
        }
    }

    pub fn set(&self, t: Timestamp) {
        if let Self::Virtual(v) = self {
            v.store(t, Ordering::Relaxed);
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Mode {
    Live,
    Replay { file: String, speed: f64 },
}

// ---------------------------------------------------------------- health

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Condition {
    /// Fresh data from the primary provider.
    Ok,
    /// Data is late, or came from a fallback provider.
    Degraded,
    /// Nothing usable for a long time: the picture has a hole.
    Down,
    /// No attempt has finished yet.
    Waiting,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct FeedStatus {
    pub name: String,
    pub expected_every_s: u64,
    pub last_success: Option<Timestamp>,
    pub last_attempt: Option<Timestamp>,
    pub last_error: Option<String>,
    pub consecutive_failures: u32,
    pub records: usize,
    pub skipped: usize,
    pub latency_ms: Option<u64>,
    pub provider: Option<String>,
    pub fallback: bool,
}

impl FeedStatus {
    pub fn condition(&self, now: Timestamp) -> Condition {
        let Some(ok) = self.last_success else {
            return if self.last_attempt.is_some() {
                Condition::Down
            } else {
                Condition::Waiting
            };
        };
        let age = (now - ok).max(0) as u64;
        let every = self.expected_every_s.max(1);
        if age > every * 6 {
            Condition::Down
        } else if age > every * 2 || self.fallback || self.consecutive_failures > 0 {
            Condition::Degraded
        } else {
            Condition::Ok
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct FeedView {
    #[serde(flatten)]
    pub status: FeedStatus,
    pub condition: Condition,
    pub age_s: Option<i64>,
}

/// What a successful poll reports to the health registry.
pub struct Success<'a> {
    pub records: usize,
    pub skipped: usize,
    pub latency_ms: u64,
    pub provider: &'a str,
    pub fallback: bool,
}

#[derive(Default)]
pub struct HealthRegistry {
    feeds: Mutex<BTreeMap<String, FeedStatus>>,
}

impl HealthRegistry {
    pub fn register(&self, name: &str, expected_every_s: u64) {
        self.feeds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(name.to_string())
            .or_insert_with(|| FeedStatus {
                name: name.to_string(),
                expected_every_s,
                ..Default::default()
            });
    }

    pub fn update(&self, name: &str, f: impl FnOnce(&mut FeedStatus)) {
        let mut g = self.feeds.lock().unwrap_or_else(|e| e.into_inner());
        let s = g.entry(name.to_string()).or_insert_with(|| FeedStatus {
            name: name.to_string(),
            ..Default::default()
        });
        f(s);
    }

    pub fn success(&self, name: &str, now: Timestamp, ok: Success<'_>) {
        self.update(name, |s| {
            s.last_attempt = Some(now);
            s.last_success = Some(now);
            s.consecutive_failures = 0;
            s.last_error = None;
            s.records = ok.records;
            s.skipped = ok.skipped;
            s.latency_ms = Some(ok.latency_ms);
            s.provider = Some(ok.provider.to_string());
            s.fallback = ok.fallback;
        });
    }

    pub fn failure(&self, name: &str, now: Timestamp, error: String) {
        self.update(name, |s| {
            s.last_attempt = Some(now);
            s.consecutive_failures += 1;
            s.last_error = Some(error);
        });
    }

    pub fn view(&self, now: Timestamp) -> Vec<FeedView> {
        self.feeds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|s| FeedView {
                condition: s.condition(now),
                age_s: s.last_success.map(|t| now - t),
                status: s.clone(),
            })
            .collect()
    }

    /// The worst condition across feeds, ignoring ones still waiting.
    pub fn overall(&self, now: Timestamp) -> Condition {
        let v = self.view(now);
        if v.iter().any(|f| f.condition == Condition::Down) {
            Condition::Down
        } else if v.iter().any(|f| f.condition == Condition::Degraded) {
            Condition::Degraded
        } else if v.iter().all(|f| f.condition == Condition::Waiting) {
            Condition::Waiting
        } else {
            Condition::Ok
        }
    }
}

// ---------------------------------------------------------------- latency

/// The last N samples of a latency, for percentiles without a histogram crate.
pub struct Window {
    samples: VecDeque<f64>,
    cap: usize,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Percentiles {
    pub count: usize,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}

impl Window {
    pub fn new(cap: usize) -> Self {
        Self {
            samples: VecDeque::with_capacity(cap),
            cap,
        }
    }

    pub fn push(&mut self, v: f64) {
        if self.samples.len() == self.cap {
            self.samples.pop_front();
        }
        self.samples.push_back(v);
    }

    pub fn percentiles(&self) -> Percentiles {
        let mut v: Vec<f64> = self.samples.iter().copied().collect();
        if v.is_empty() {
            return Percentiles::default();
        }
        v.sort_by(f64::total_cmp);
        let q = |p: f64| {
            let i = ((v.len() as f64 - 1.0) * p).round() as usize;
            (v[i] * 100.0).round() / 100.0
        };
        Percentiles {
            count: v.len(),
            p50: q(0.5),
            p95: q(0.95),
            p99: q(0.99),
            max: q(1.0),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct LatencyReport {
    /// A full engine pass over every flight, plus publishing (ms).
    pub engine_cycle_ms: Percentiles,
    /// An incremental pass over the flights one frame moved (ms).
    pub delta_cycle_ms: Percentiles,
    /// A frame arriving to its effect leaving on the WebSocket (ms).
    pub ingest_to_publish_ms: Percentiles,
}

// ---------------------------------------------------------------- view

#[derive(Clone, Debug, Default, Serialize)]
pub struct View {
    pub t: Timestamp,
    pub cycle: u64,
    /// Sorted by ICAO address.
    pub flights: Arc<Vec<Arc<Aircraft>>>,
    /// Most urgent first.
    pub alerts: Arc<Vec<Arc<ActiveAlert>>>,
}

#[derive(Default)]
struct Weather {
    feeds: BTreeMap<String, Vec<Hazard>>,
    pireps: Vec<Pirep>,
    metars: HashMap<String, Metar>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AreaStatus {
    pub name: String,
    pub last_frame: Timestamp,
    pub aircraft: usize,
    pub provider: String,
}

pub struct Store {
    pub clock: Clock,
    pub mode: Mode,
    pub cfg: EngineConfig,
    pub health: HealthRegistry,
    pub notify: Notify,
    traffic: Mutex<BTreeMap<String, Arc<Aircraft>>>,
    areas: Mutex<BTreeMap<String, AreaStatus>>,
    weather: Mutex<Weather>,
    index: ArcSwap<HazardIndex>,
    book: Mutex<AlertBook>,
    view: ArcSwap<View>,
    tx: broadcast::Sender<Arc<str>>,
    pending: Mutex<Vec<Instant>>,
    /// hex -> seen_at of the last position each client was sent.
    published: Mutex<HashMap<String, Timestamp>>,
    cycle_ms: Mutex<Window>,
    delta_ms: Mutex<Window>,
    /// Flights with a new position since the last engine pass.
    dirty: Mutex<HashSet<String>>,
    /// Hazards or PIREPs changed: the next pass must re-evaluate everyone.
    weather_dirty: AtomicBool,
    /// Last evaluation's alerts, per flight.
    by_flight: Mutex<HashMap<String, Vec<Alert>>>,
    publish_ms: Mutex<Window>,
    cycles: AtomicU64,
    frames: AtomicU64,
    started: Instant,
}

/// Outbound WebSocket messages. Serialized once, shared by every client.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Outbound<'a> {
    /// Keyframe (`full`) or delta: rows for flights whose position changed
    /// since the last publish, and the ICAO addresses that left the picture.
    /// `sent_ms` is wall-clock publish time, so clients can measure delivery latency.
    Traffic {
        t: Timestamp,
        cycle: u64,
        sent_ms: f64,
        full: bool,
        flights: Vec<CompactFlight<'a>>,
        removed: Vec<String>,
    },
    Alert {
        t: Timestamp,
        event: &'a AlertEvent,
    },
    Weather {
        t: Timestamp,
        hazards: Vec<&'a Hazard>,
        pireps: &'a [Pirep],
    },
    Health {
        t: Timestamp,
        feeds: Vec<FeedView>,
        latency: LatencyReport,
        areas: Vec<AreaStatus>,
    },
}

/// [hex, callsign, lat, lon, alt_ft, gs_kt, track, type, vrate]: a third the
/// size of the object form, which matters at a few thousand aircraft a cycle.
#[derive(Serialize)]
struct CompactFlight<'a>(
    &'a str,
    Option<&'a str>,
    f64,
    f64,
    Option<i32>,
    Option<i32>,
    Option<i32>,
    Option<&'a str>,
    Option<i32>,
);

impl Store {
    pub fn new(clock: Clock, mode: Mode, cfg: EngineConfig, channel: usize) -> Arc<Self> {
        let (tx, _) = broadcast::channel(channel);
        Arc::new(Self {
            clock,
            mode,
            cfg,
            health: HealthRegistry::default(),
            notify: Notify::new(),
            traffic: Mutex::default(),
            areas: Mutex::default(),
            weather: Mutex::default(),
            index: ArcSwap::from_pointee(HazardIndex::default()),
            book: Mutex::new(AlertBook::default()),
            view: ArcSwap::from_pointee(View::default()),
            tx,
            pending: Mutex::default(),
            published: Mutex::default(),
            cycle_ms: Mutex::new(Window::new(2048)),
            delta_ms: Mutex::new(Window::new(2048)),
            dirty: Mutex::default(),
            weather_dirty: AtomicBool::new(true),
            by_flight: Mutex::default(),
            publish_ms: Mutex::new(Window::new(4096)),
            cycles: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            started: Instant::now(),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<str>> {
        self.tx.subscribe()
    }

    pub fn client_count(&self) -> usize {
        self.tx.receiver_count()
    }

    pub fn view(&self) -> Arc<View> {
        self.view.load_full()
    }

    pub fn index(&self) -> Arc<HazardIndex> {
        self.index.load_full()
    }

    pub fn uptime_s(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    pub fn frames_applied(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    pub fn metar(&self, station: &str) -> Option<Metar> {
        self.weather
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metars
            .get(&station.to_ascii_uppercase())
            .cloned()
    }

    pub fn put_metar(&self, m: Metar) {
        self.weather
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metars
            .insert(m.station.clone(), m);
    }

    pub fn areas(&self) -> Vec<AreaStatus> {
        self.areas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    pub fn latency(&self) -> LatencyReport {
        LatencyReport {
            engine_cycle_ms: self
                .cycle_ms
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .percentiles(),
            delta_cycle_ms: self
                .delta_ms
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .percentiles(),
            ingest_to_publish_ms: self
                .publish_ms
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .percentiles(),
        }
    }

    pub fn reset_latency(&self) {
        *self.cycle_ms.lock().unwrap_or_else(|e| e.into_inner()) = Window::new(2048);
        *self.delta_ms.lock().unwrap_or_else(|e| e.into_inner()) = Window::new(2048);
        *self.publish_ms.lock().unwrap_or_else(|e| e.into_inner()) = Window::new(4096);
    }

    /// Forgets everything (a replay looping back to its start).
    pub fn reset(&self) {
        self.traffic
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.areas.lock().unwrap_or_else(|e| e.into_inner()).clear();
        *self.weather.lock().unwrap_or_else(|e| e.into_inner()) = Weather::default();
        *self.book.lock().unwrap_or_else(|e| e.into_inner()) = AlertBook::default();
        self.index.store(Arc::new(HazardIndex::default()));
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.dirty.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.by_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.weather_dirty.store(true, Ordering::Release);
        // `published` is kept on purpose: the next delta then lists every
        // old flight as removed, which is what clients need to hear.
    }

    /// Applies one frame to the picture and wakes the engine.
    pub fn apply(&self, arrived: Arrived) {
        self.frames.fetch_add(1, Ordering::Relaxed);
        let now = self.clock.now();
        match arrived.frame {
            Frame::Traffic {
                t,
                area,
                provider,
                aircraft,
                ..
            } => {
                let n = aircraft.len();
                let mut map = self.traffic.lock().unwrap_or_else(|e| e.into_inner());
                let mut dirty = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
                for ac in aircraft {
                    match map.get(&ac.hex) {
                        Some(cur) if cur.seen_at >= ac.seen_at => {}
                        _ => {
                            dirty.insert(ac.hex.clone());
                            map.insert(ac.hex.clone(), Arc::new(ac));
                        }
                    }
                }
                drop(dirty);
                drop(map);
                self.areas.lock().unwrap_or_else(|e| e.into_inner()).insert(
                    area.clone(),
                    AreaStatus {
                        name: area,
                        last_frame: t,
                        aircraft: n,
                        provider,
                    },
                );
            }
            Frame::Hazards { feed, hazards, .. } => {
                self.weather
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .feeds
                    .insert(feed, hazards);
                self.rebuild_index(now);
            }
            Frame::Pireps { pireps, .. } => {
                self.weather
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pireps = pireps;
                self.rebuild_index(now);
            }
            Frame::Metars { metars, .. } => {
                let mut w = self.weather.lock().unwrap_or_else(|e| e.into_inner());
                for m in metars {
                    w.metars.insert(m.station.clone(), m);
                }
            }
        }
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(arrived.at);
        self.notify.notify_one();
    }

    /// Rebuilds the R-trees from the current weather and pushes the weather
    /// layer to clients. Expired products and stale PIREPs are dropped here.
    fn rebuild_index(&self, now: Timestamp) {
        let (hazards, pireps) = {
            let w = self.weather.lock().unwrap_or_else(|e| e.into_inner());
            let hazards: Vec<Hazard> = w
                .feeds
                .values()
                .flatten()
                .filter(|h| h.valid_to >= now)
                .cloned()
                .collect();
            let pireps: Vec<Pirep> = w
                .pireps
                .iter()
                .filter(|p| now - p.obs_time <= self.cfg.pirep_max_age_s)
                .cloned()
                .collect();
            (hazards, pireps)
        };
        let idx = HazardIndex::build(hazards, pireps);
        self.weather_dirty.store(true, Ordering::Release);
        self.send(&Outbound::Weather {
            t: now,
            hazards: visible_hazards(&idx, now),
            pireps: idx.pireps(),
        });
        self.index.store(Arc::new(idx));
    }

    /// The weather message a new client gets on connect.
    pub fn weather_message(&self) -> Arc<str> {
        let idx = self.index();
        let now = self.clock.now();
        serialize(&Outbound::Weather {
            t: now,
            hazards: visible_hazards(&idx, now),
            pireps: idx.pireps(),
        })
    }

    pub fn traffic_message(&self) -> Arc<str> {
        let v = self.view();
        serialize(&Outbound::Traffic {
            t: v.t,
            cycle: v.cycle,
            sent_ms: crate::bench::now_ms(),
            full: true,
            flights: compact(v.flights.iter().map(|a| &**a)),
            removed: Vec::new(),
        })
    }

    pub fn health_message(&self) -> Arc<str> {
        let now = self.clock.now();
        serialize(&Outbound::Health {
            t: now,
            feeds: self.health.view(now),
            latency: self.latency(),
            areas: self.areas(),
        })
    }

    fn send(&self, msg: &Outbound<'_>) {
        // No receivers is fine: nobody is watching.
        let _ = self.tx.send(serialize(msg));
    }

    /// One engine pass: age out stale targets, evaluate every flight, diff the
    /// alerts, publish. CPU work runs on the blocking pool so it can't stall
    /// the async runtime that serves sockets.
    /// One engine pass. A `full` pass re-projects every flight; otherwise
    /// only the flights whose position changed since the last pass are
    /// re-evaluated and everyone else keeps last pass's result. New weather
    /// always forces a full pass. CPU work runs on the blocking pool so it
    /// can't stall the async runtime that serves sockets.
    pub async fn cycle(self: &Arc<Self>, full: bool) {
        let started = Instant::now();
        let now = self.clock.now();
        let full = self.weather_dirty.swap(false, Ordering::AcqRel) | full;
        let dirty: HashSet<String> =
            std::mem::take(&mut *self.dirty.lock().unwrap_or_else(|e| e.into_inner()));
        let flights: Vec<Arc<Aircraft>> = {
            let mut map = self.traffic.lock().unwrap_or_else(|e| e.into_inner());
            let horizon = self.cfg.max_position_age_s;
            map.retain(|_, a| now - a.seen_at <= horizon && a.seen_at <= now + 30);
            map.values().cloned().collect() // refcount bumps, already sorted
        };
        let idx = self.index();
        let cfg = self.cfg.clone();
        let (flights, fresh, evaluated) = tokio::task::spawn_blocking(move || {
            let alerts = if full {
                engine::evaluate(&flights, &idx, now, &cfg)
            } else {
                let moved: Vec<Arc<Aircraft>> = flights
                    .iter()
                    .filter(|a| dirty.contains(&a.hex))
                    .cloned()
                    .collect();
                engine::evaluate(&moved, &idx, now, &cfg)
            };
            let evaluated = if full { None } else { Some(dirty) };
            (flights, alerts, evaluated)
        })
        .await
        .expect("engine task panicked");

        // Merge into the per-flight results, then let the book diff them.
        let evaluated_n = evaluated.as_ref().map_or(flights.len(), HashSet::len);
        let (events, active) = {
            let mut by = self.by_flight.lock().unwrap_or_else(|e| e.into_inner());
            match &evaluated {
                None => by.clear(),
                Some(hexes) => {
                    for h in hexes {
                        by.remove(h);
                    }
                    let live: HashSet<&str> = flights.iter().map(|a| a.hex.as_str()).collect();
                    by.retain(|hex, _| live.contains(hex.as_str()));
                }
            }
            for a in fresh {
                by.entry(a.hex.clone()).or_default().push(a);
            }
            let mut book = self.book.lock().unwrap_or_else(|e| e.into_inner());
            let events = book.reconcile(by.values().flatten(), now);
            (events, book.sorted())
        };
        let cycle = self.cycles.fetch_add(1, Ordering::Relaxed) + 1;
        let view = View {
            t: now,
            cycle,
            flights: Arc::new(flights),
            alerts: Arc::new(active),
        };

        // Deltas: an area frame moves a few hundred of several thousand
        // aircraft, so sending only those cuts the bytes per client ~10x.
        // A periodic keyframe bounds any drift.
        let full = cycle % 120 == 1;
        let (changed, removed) = {
            let mut sent = self.published.lock().unwrap_or_else(|e| e.into_inner());
            let mut changed: Vec<&Aircraft> = Vec::new();
            let mut live: HashSet<&str> = HashSet::with_capacity(view.flights.len());
            for a in view.flights.iter().filter(|a| !a.on_ground) {
                live.insert(&a.hex);
                match sent.get_mut(&a.hex) {
                    Some(t) if *t == a.seen_at && !full => {}
                    Some(t) => {
                        *t = a.seen_at;
                        changed.push(a);
                    }
                    None => {
                        sent.insert(a.hex.clone(), a.seen_at);
                        changed.push(a);
                    }
                }
            }
            let removed: Vec<String> = sent
                .keys()
                .filter(|k| !live.contains(k.as_str()))
                .cloned()
                .collect();
            for k in &removed {
                sent.remove(k);
            }
            (changed, removed)
        };
        metrics::counter!("dispatch_traffic_rows_sent_total").increment(changed.len() as u64);
        self.send(&Outbound::Traffic {
            t: now,
            cycle,
            sent_ms: crate::bench::now_ms(),
            full,
            flights: compact(changed.into_iter()),
            removed,
        });
        for e in &events {
            self.send(&Outbound::Alert { t: now, event: e });
        }
        let engine_ms = started.elapsed().as_secs_f64() * 1000.0;
        metrics::counter!("dispatch_flights_evaluated_total").increment(evaluated_n as u64);

        metrics::gauge!("dispatch_flights").set(view.flights.len() as f64);
        for (lvl, name) in [(1, "advisory"), (2, "caution"), (3, "warning")] {
            let n = view
                .alerts
                .iter()
                .filter(|a| a.alert.level as u8 == lvl)
                .count();
            metrics::gauge!("dispatch_alerts_active", "level" => name).set(n as f64);
        }
        metrics::histogram!("dispatch_engine_cycle_seconds").record(engine_ms / 1000.0);
        metrics::counter!("dispatch_alert_events_total").increment(events.len() as u64);

        self.view.store(Arc::new(view));
        let published = Instant::now();
        let arrivals: Vec<Instant> =
            std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()));
        {
            let mut w = self.publish_ms.lock().unwrap_or_else(|e| e.into_inner());
            for a in arrivals {
                let ms = published.duration_since(a).as_secs_f64() * 1000.0;
                w.push(ms);
                metrics::histogram!("dispatch_ingest_to_publish_seconds").record(ms / 1000.0);
            }
        }
        if evaluated.is_none() {
            self.cycle_ms
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(engine_ms);
        } else {
            self.delta_ms
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(engine_ms);
        }
        if cycle % 3 == 1 {
            let _ = self.tx.send(self.health_message());
        }
    }

    /// Ack from REST or MCP. Returns the updated alert.
    pub fn acknowledge(&self, id: &str, by: &str, note: Option<String>) -> Option<ActiveAlert> {
        let now = self.clock.now();
        let ev = self
            .book
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .acknowledge(id, by, note, now)?;
        self.send(&Outbound::Alert { t: now, event: &ev });
        // Reflect it in the published view right away.
        let cur = self.view();
        let alerts = self.book.lock().unwrap_or_else(|e| e.into_inner()).sorted();
        self.view.store(Arc::new(View {
            alerts: Arc::new(alerts),
            ..(*cur).clone()
        }));
        match ev {
            AlertEvent::Acknowledged { alert } => Some(alert),
            _ => None,
        }
    }
}

fn serialize<T: Serialize>(v: &T) -> Arc<str> {
    serde_json::to_string(v)
        .map(Arc::from)
        .unwrap_or_else(|_| Arc::from("{}"))
}

fn compact<'a>(flights: impl Iterator<Item = &'a Aircraft>) -> Vec<CompactFlight<'a>> {
    flights
        .filter(|a| !a.on_ground)
        .map(|a| {
            CompactFlight(
                &a.hex,
                a.callsign.as_deref(),
                (a.pos.lat * 1e4).round() / 1e4,
                (a.pos.lon * 1e4).round() / 1e4,
                a.alt_ft,
                a.gs_kt.map(|v| v.round() as i32),
                a.track_deg.map(|v| v.round() as i32),
                a.type_code.as_deref(),
                a.vrate_fpm.map(|v| v.round() as i32),
            )
        })
        .collect()
}

/// Hazards in force now or within the next three hours.
pub fn visible_hazards(idx: &HazardIndex, now: Timestamp) -> Vec<&Hazard> {
    idx.hazards()
        .iter()
        .filter(|h| h.valid_to >= now && h.valid_from <= now + 3 * 3600)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_percentiles() {
        let mut w = Window::new(100);
        for i in 1..=200 {
            w.push(f64::from(i));
        }
        let p = w.percentiles();
        assert_eq!(p.count, 100, "keeps the newest 100");
        assert_eq!(p.p50, 151.0);
        assert_eq!(p.max, 200.0);
    }

    #[test]
    fn feed_conditions() {
        let mut s = FeedStatus {
            expected_every_s: 60,
            ..Default::default()
        };
        assert_eq!(s.condition(1000), Condition::Waiting);
        s.last_attempt = Some(1000);
        assert_eq!(s.condition(1000), Condition::Down);
        s.last_success = Some(1000);
        assert_eq!(s.condition(1060), Condition::Ok);
        assert_eq!(s.condition(1200), Condition::Degraded);
        assert_eq!(s.condition(1400), Condition::Down);
        s.fallback = true;
        assert_eq!(s.condition(1060), Condition::Degraded);
    }
}
