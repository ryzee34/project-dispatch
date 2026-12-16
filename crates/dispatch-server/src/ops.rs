//! Dispatcher queries, shared by the REST API and the MCP tools so the two
//! can never disagree about what's going on.

use std::sync::Arc;

use dispatch_core::alerts::ActiveAlert;
use dispatch_core::engine::{AlertLevel, PathPoint, flight_level, project};
use dispatch_core::geo::{LatLon, bearing_deg, distance_nm};
use dispatch_core::route::{self, Airport, RouteAdvice, RoutePlan};
use dispatch_core::{Aircraft, Hazard, HazardKind, Metar, Pirep, Severity, Timestamp};
use dispatch_feeds::fetch::Http;
use dispatch_feeds::sources::AwcSource;
use schemars::JsonSchema;
use serde::Serialize;

use crate::store::{Condition, FeedView, LatencyReport, Mode, Store, visible_hazards};

/// Live-mode handles for on-demand lookups (a METAR that isn't cached yet).
pub struct LiveLinks {
    pub http: Http,
    pub awc: AwcSource,
}

#[derive(Clone)]
pub struct App {
    pub store: Arc<Store>,
    pub live: Option<Arc<LiveLinks>>,
    /// Public demo mode: nobody can acknowledge alerts, over REST or MCP.
    pub read_only: bool,
    /// Route scoring is the one CPU-heavy request: cap how many run at once
    /// so a burst can't starve the engine on a small instance.
    route_slots: Arc<tokio::sync::Semaphore>,
}

/// Concurrent route scorings allowed before new ones are turned away.
pub const ROUTE_SLOTS: usize = 2;

pub enum RouteFailure {
    /// Every slot is busy; try again shortly.
    Busy,
    Bad(String),
    Internal,
}

impl App {
    pub fn new(store: Arc<Store>, live: Option<Arc<LiveLinks>>) -> Self {
        Self {
            store,
            live,
            read_only: false,
            route_slots: Arc::new(tokio::sync::Semaphore::new(ROUTE_SLOTS)),
        }
    }

    pub fn read_only(mut self, on: bool) -> Self {
        self.read_only = on;
        self
    }

    /// [`route_report`] off the async workers, within the concurrency cap.
    pub async fn route(
        &self,
        from: String,
        to: String,
        fl: u32,
        speed_kt: f64,
        depart_in_min: u32,
    ) -> Result<RouteReport, RouteFailure> {
        let Ok(permit) = self.route_slots.clone().try_acquire_owned() else {
            metrics::counter!("dispatch_route_busy_total").increment(1);
            return Err(RouteFailure::Busy);
        };
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            route_report(&store, &from, &to, fl, speed_kt, depart_in_min)
        })
        .await
        .map_err(|_| RouteFailure::Internal)?
        .map_err(RouteFailure::Bad)
    }
}

fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_uppercase()
}

/// Finds a flight by ICAO hex, callsign or registration.
pub fn find_flight(store: &Store, query: &str) -> Option<Aircraft> {
    let q = norm(query);
    let view = store.view();
    let by = |f: &dyn Fn(&Aircraft) -> Option<String>| {
        view.flights
            .iter()
            .find(|a| f(a).is_some_and(|v| norm(&v) == q))
            .map(|a| (**a).clone())
    };
    by(&|a| Some(a.hex.clone()))
        .or_else(|| by(&|a| a.callsign.clone()))
        .or_else(|| by(&|a| a.registration.clone()))
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct AirportRef {
    pub icao: String,
    pub name: String,
    pub distance_nm: f64,
    /// True bearing from the airport to the point.
    pub bearing_from_deg: f64,
}

fn airport_ref(a: &Airport, p: LatLon) -> AirportRef {
    AirportRef {
        icao: a.icao.clone(),
        name: a.name.clone(),
        distance_nm: round1(distance_nm(a.pos, p)),
        bearing_from_deg: bearing_deg(a.pos, p).round(),
    }
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct PirepView {
    pub raw: String,
    pub aircraft_type: Option<String>,
    pub altitude: Option<String>,
    pub turbulence: Option<String>,
    pub icing: Option<String>,
    pub urgent: bool,
    pub age_min: i64,
    pub distance_nm: f64,
}

fn pirep_view(p: &Pirep, from: LatLon, now: Timestamp) -> PirepView {
    PirepView {
        raw: p.raw.clone(),
        aircraft_type: p.aircraft_type.clone(),
        altitude: p.alt_ft.map(flight_level),
        turbulence: p.turbulence.map(|s| s.as_str().to_string()),
        icing: p.icing.map(|s| s.as_str().to_string()),
        urgent: p.urgent,
        age_min: (now - p.obs_time) / 60,
        distance_nm: round1(distance_nm(from, p.pos)),
    }
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct HazardView {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub severity: String,
    pub floor: String,
    pub ceiling: String,
    pub active_now: bool,
    pub valid_from: Timestamp,
    pub valid_to: Timestamp,
    /// 0 when the point is inside the area.
    pub distance_nm: f64,
    pub raw: Option<String>,
}

/// Distance from `p` to the outline of `h` (0 inside), sampling each edge.
fn distance_to_area(h: &Hazard, p: LatLon) -> f64 {
    if h.area.contains(p) {
        return 0.0;
    }
    let ring = h.area.ring();
    let mut best = f64::INFINITY;
    for i in 0..ring.len() {
        let (a, b) = (ring[i], ring[(i + 1) % ring.len()]);
        for k in 0..=8 {
            let f = f64::from(k) / 8.0;
            let q = LatLon::new(a.lat + (b.lat - a.lat) * f, a.lon + (b.lon - a.lon) * f);
            best = best.min(distance_nm(p, q));
        }
    }
    best
}

fn hazard_view(h: &Hazard, from: LatLon, now: Timestamp) -> HazardView {
    HazardView {
        id: h.id.clone(),
        label: h.label.clone(),
        kind: h.kind.as_str().to_string(),
        severity: h.severity.as_str().to_string(),
        floor: if h.floor_ft == 0 {
            "SFC".into()
        } else {
            flight_level(h.floor_ft)
        },
        ceiling: flight_level(h.ceiling_ft),
        active_now: h.active_at(now),
        valid_from: h.valid_from,
        valid_to: h.valid_to,
        distance_nm: round1(distance_to_area(h, from)),
        raw: h.raw.clone(),
    }
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct FlightBrief {
    pub hex: String,
    pub callsign: Option<String>,
    pub registration: Option<String>,
    pub aircraft_type: Option<String>,
    pub position: LatLonView,
    pub altitude: String,
    pub groundspeed_kt: Option<i32>,
    pub track_deg: Option<i32>,
    pub vertical_rate_fpm: Option<i32>,
    pub squawk: Option<String>,
    pub position_age_s: i64,
    pub provider: String,
    pub near: Option<AirportRef>,
    /// Dead-reckoned path every 5 minutes over the engine horizon.
    pub projected: Vec<PathView>,
    pub alerts: Vec<AlertView>,
    /// Moderate-or-worse PIREPs within 100 nm and 6,000 ft, last 90 minutes.
    pub pireps_nearby: Vec<PirepView>,
}

#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
pub struct LatLonView {
    pub lat: f64,
    pub lon: f64,
}

impl From<LatLon> for LatLonView {
    fn from(p: LatLon) -> Self {
        Self {
            lat: (p.lat * 1e4).round() / 1e4,
            lon: (p.lon * 1e4).round() / 1e4,
        }
    }
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct PathView {
    pub minute: u32,
    pub position: LatLonView,
    pub altitude: String,
}

impl From<&PathPoint> for PathView {
    fn from(p: &PathPoint) -> Self {
        Self {
            minute: p.minute,
            position: p.pos.into(),
            altitude: flight_level(p.alt_ft),
        }
    }
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct AlertView {
    pub id: String,
    pub flight: String,
    pub level: String,
    pub kind: String,
    pub severity: String,
    pub eta_min: u32,
    pub summary: String,
    pub entry: LatLonView,
    pub entry_altitude: String,
    pub first_seen_min_ago: i64,
    pub acknowledged_by: Option<String>,
    pub ack_note: Option<String>,
}

pub fn alert_view(a: &ActiveAlert, now: Timestamp) -> AlertView {
    AlertView {
        id: a.alert.id.clone(),
        flight: a
            .alert
            .callsign
            .clone()
            .unwrap_or_else(|| a.alert.hex.clone()),
        level: level_str(a.alert.level).into(),
        kind: a.alert.kind.as_str().into(),
        severity: a.alert.severity.as_str().into(),
        eta_min: a.alert.eta_min,
        summary: a.alert.summary.clone(),
        entry: a.alert.entry.into(),
        entry_altitude: flight_level(a.alert.entry_alt_ft),
        first_seen_min_ago: (now - a.first_seen) / 60,
        acknowledged_by: a.ack.as_ref().map(|k| k.by.clone()),
        ack_note: a.ack.as_ref().and_then(|k| k.note.clone()),
    }
}

pub fn level_str(l: AlertLevel) -> &'static str {
    match l {
        AlertLevel::Advisory => "advisory",
        AlertLevel::Caution => "caution",
        AlertLevel::Warning => "warning",
    }
}

pub fn parse_level(s: &str) -> Option<AlertLevel> {
    match s.trim().to_ascii_lowercase().as_str() {
        "advisory" => Some(AlertLevel::Advisory),
        "caution" => Some(AlertLevel::Caution),
        "warning" => Some(AlertLevel::Warning),
        _ => None,
    }
}

pub fn flight_brief(store: &Store, query: &str) -> Option<FlightBrief> {
    let ac = find_flight(store, query)?;
    let now = store.clock.now();
    let view = store.view();
    let idx = store.index();
    let path = project(&ac, now, &store.cfg);
    let mut pireps: Vec<PirepView> = idx
        .pireps_near(ac.pos, 100.0)
        .filter(|(_, p, _)| now - p.obs_time <= 90 * 60)
        .filter(|(_, p, _)| {
            p.turbulence
                .max(p.icing)
                .is_some_and(|s| s >= Severity::Moderate)
        })
        .filter(|(_, p, _)| match (p.alt_ft, ac.alt_ft) {
            (Some(a), Some(b)) => (a - b).abs() <= 6_000,
            _ => true,
        })
        .map(|(_, p, _)| pirep_view(p, ac.pos, now))
        .collect();
    pireps.sort_by(|a, b| a.distance_nm.total_cmp(&b.distance_nm));
    pireps.truncate(8);
    Some(FlightBrief {
        hex: ac.hex.clone(),
        callsign: ac.callsign.clone(),
        registration: ac.registration.clone(),
        aircraft_type: ac.type_code.clone(),
        position: ac.pos.into(),
        altitude: ac
            .alt_ft
            .map(flight_level)
            .unwrap_or_else(|| "unknown".into()),
        groundspeed_kt: ac.gs_kt.map(|v| v.round() as i32),
        track_deg: ac.track_deg.map(|v| v.round() as i32),
        vertical_rate_fpm: ac.vrate_fpm.map(|v| v.round() as i32),
        squawk: ac.squawk.clone(),
        position_age_s: now - ac.seen_at,
        provider: ac.source.clone(),
        near: route::nearest_airport(ac.pos).map(|(a, _)| airport_ref(a, ac.pos)),
        projected: path
            .iter()
            .filter(|p| p.minute % 5 == 0)
            .map(PathView::from)
            .collect(),
        alerts: view
            .alerts
            .iter()
            .filter(|a| a.alert.hex == ac.hex)
            .map(|a| alert_view(a, now))
            .collect(),
        pireps_nearby: pireps,
    })
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct AreaReport {
    pub center: LatLonView,
    pub radius_nm: f64,
    pub hazards: Vec<HazardView>,
    pub pireps: Vec<PirepView>,
}

pub fn hazards_near(
    store: &Store,
    center: LatLon,
    radius_nm: f64,
    alt_ft: Option<(i32, i32)>,
) -> AreaReport {
    let now = store.clock.now();
    let idx = store.index();
    let mut hazards: Vec<HazardView> = visible_hazards(&idx, now)
        .into_iter()
        .filter(|h| {
            h.kind.affects_enroute()
                || matches!(h.kind, HazardKind::Ifr | HazardKind::MountainObscuration)
        })
        .filter(|h| alt_ft.is_none_or(|(lo, hi)| h.ceiling_ft >= lo && h.floor_ft <= hi))
        .map(|h| hazard_view(h, center, now))
        .filter(|v| v.distance_nm <= radius_nm)
        .collect();
    hazards.sort_by(|a, b| {
        a.distance_nm
            .total_cmp(&b.distance_nm)
            .then(b.active_now.cmp(&a.active_now))
    });
    let mut pireps: Vec<PirepView> = idx
        .pireps_near(center, radius_nm)
        .filter(|(_, p, _)| {
            alt_ft.is_none_or(|(lo, hi)| p.alt_ft.is_none_or(|a| a >= lo && a <= hi))
        })
        .map(|(_, p, _)| pirep_view(p, center, now))
        .collect();
    pireps.sort_by_key(|p| p.age_min);
    pireps.truncate(25);
    AreaReport {
        center: center.into(),
        radius_nm,
        hazards,
        pireps,
    }
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct AirportConditions {
    pub icao: String,
    pub name: String,
    pub metar: Option<MetarView>,
    pub hazards: AreaReport,
    /// Airborne flights within 40 nm.
    pub traffic_nearby: usize,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct MetarView {
    pub raw: String,
    pub flight_category: Option<String>,
    pub wind: Option<String>,
    pub visibility_sm: Option<f64>,
    pub ceiling_ft: Option<i32>,
    pub weather: Option<String>,
    pub age_min: i64,
}

fn metar_view(m: &Metar, now: Timestamp) -> MetarView {
    let wind = m.wind_kt.map(|kt| {
        let dir = m
            .wind_dir_deg
            .map(|d| format!("{d:03}"))
            .unwrap_or_else(|| "VRB".into());
        match m.gust_kt {
            Some(g) => format!("{dir}@{kt}G{g}kt"),
            None => format!("{dir}@{kt}kt"),
        }
    });
    MetarView {
        raw: m.raw.clone(),
        flight_category: m
            .flight_category
            .map(|c| format!("{c:?}").to_ascii_uppercase()),
        wind,
        visibility_sm: m.visibility_sm,
        ceiling_ft: m.ceiling_ft,
        weather: m.wx.clone(),
        age_min: (now - m.obs_time) / 60,
    }
}

pub async fn airport_conditions(app: &App, code: &str) -> Result<AirportConditions, String> {
    let ap = route::find_airport(code).ok_or_else(|| {
        format!("unknown airport {code:?}; use an ICAO (KDEN) or IATA (DEN) code")
    })?;
    let store = &app.store;
    let now = store.clock.now();
    let mut metar = store.metar(&ap.icao);
    let stale = metar.as_ref().is_none_or(|m| now - m.obs_time > 75 * 60);
    if stale && let Some(live) = &app.live {
        let url = live.awc.metar_url(&[&ap.icao]);
        if let Ok(f) = live.awc.get(&live.http, &live.awc.metar, &url).await
            && let Ok(p) = dispatch_feeds::awc::parse_metars(&f.body)
        {
            for m in p.items {
                store.put_metar(m.clone());
                metar = Some(m);
            }
        }
    }
    let traffic_nearby = store
        .view()
        .flights
        .iter()
        .filter(|a| !a.on_ground && distance_nm(a.pos, ap.pos) <= 40.0)
        .count();
    Ok(AirportConditions {
        icao: ap.icao.clone(),
        name: ap.name.clone(),
        metar: metar.as_ref().map(|m| metar_view(m, now)),
        hazards: hazards_near(store, ap.pos, 60.0, None),
        traffic_nearby,
    })
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct RouteOptionView {
    pub name: String,
    pub cruise: String,
    pub distance_nm: f64,
    pub extra_nm: f64,
    pub extra_min: i32,
    pub extra_fuel_lb: f64,
    pub risk: f64,
    pub risk_avoided: f64,
    pub exposures: Vec<ExposureView>,
    /// Lat/lon every few minutes, for drawing.
    pub path: Vec<[f64; 2]>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct ExposureView {
    pub label: String,
    pub kind: String,
    pub severity: String,
    pub enter_min: u32,
    pub exit_min: u32,
    pub minutes: u32,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct RouteReport {
    pub from: String,
    pub to: String,
    pub depart_in_min: u32,
    pub speed_kt: f64,
    /// Best first; "filed" is the great-circle route at the requested level.
    pub options: Vec<RouteOptionView>,
    pub recommendation: String,
}

pub fn route_report(
    store: &Store,
    from: &str,
    to: &str,
    cruise_fl: u32,
    speed_kt: f64,
    depart_in_min: u32,
) -> Result<RouteReport, String> {
    let a = route::find_airport(from).ok_or_else(|| format!("unknown airport {from:?}"))?;
    let b = route::find_airport(to).ok_or_else(|| format!("unknown airport {to:?}"))?;
    if a.icao == b.icao {
        return Err("origin and destination are the same airport".into());
    }
    if !(100..=450).contains(&cruise_fl) {
        return Err("cruise_fl must be between 100 and 450 (flight level, e.g. 360)".into());
    }
    if !(150.0..=650.0).contains(&speed_kt) {
        return Err("speed_kt must be between 150 and 650".into());
    }
    let plan = RoutePlan {
        waypoints: vec![a.pos, b.pos],
        cruise_alt_ft: (cruise_fl * 100) as i32,
        speed_kt,
        depart: store.clock.now() + i64::from(depart_in_min) * 60,
        climb_fpm: 2_000.0,
    };
    let RouteAdvice { options, .. } = route::advise(&plan, &store.index(), &store.cfg, 12.0);
    let views: Vec<RouteOptionView> = options
        .iter()
        .map(|o| RouteOptionView {
            name: o.name.clone(),
            cruise: flight_level(o.score.cruise_alt_ft),
            distance_nm: o.score.distance_nm,
            extra_nm: o.extra_nm,
            extra_min: o.extra_min,
            extra_fuel_lb: o.extra_fuel_lb,
            risk: o.score.risk,
            risk_avoided: o.risk_avoided,
            exposures: o
                .score
                .exposures
                .iter()
                .map(|e| ExposureView {
                    label: e.label.clone(),
                    kind: e.kind.as_str().into(),
                    severity: e.severity.as_str().into(),
                    enter_min: e.enter_min,
                    exit_min: e.exit_min,
                    minutes: e.minutes,
                })
                .collect(),
            path: o
                .score
                .path
                .iter()
                .step_by(3)
                .map(|p| [(p.lat * 1e3).round() / 1e3, (p.lon * 1e3).round() / 1e3])
                .collect(),
        })
        .collect();
    let filed = views
        .iter()
        .find(|o| o.name == "filed")
        .expect("filed option is always present");
    let best = &views[0];
    let recommendation = if filed.risk == 0.0 {
        "The filed route is clean of known hazards at that level.".to_string()
    } else if best.name == "filed" {
        format!(
            "Keep the filed route: it crosses {} hazard minutes, but every alternative costs more than it saves.",
            filed.exposures.iter().map(|e| e.minutes).sum::<u32>()
        )
    } else if best.name.starts_with("FL") {
        format!(
            "Plan {} instead of {}: same route, avoids {:.1} of {:.1} weighted hazard minutes at no extra distance.",
            best.cruise, filed.cruise, best.risk_avoided, filed.risk
        )
    } else {
        format!(
            "Take the {} dogleg at {}: avoids {:.1} of {:.1} weighted hazard minutes for {:+.0} nm, {:+} min and about {:.0} lb of fuel.",
            best.name,
            best.cruise,
            best.risk_avoided,
            filed.risk,
            best.extra_nm,
            best.extra_min,
            best.extra_fuel_lb
        )
    };
    Ok(RouteReport {
        from: a.icao.clone(),
        to: b.icao.clone(),
        depart_in_min,
        speed_kt,
        options: {
            // The best five, plus the filed route for comparison when it isn't among them.
            let filed_at = views.iter().position(|o| o.name == "filed").unwrap_or(0);
            let mut v: Vec<RouteOptionView> = views.iter().take(5).cloned().collect();
            if filed_at >= 5 {
                v.push(views[filed_at].clone());
            }
            v
        },
        recommendation,
    })
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct Overview {
    pub mode: String,
    pub data_time: Timestamp,
    pub flights_tracked: usize,
    pub warnings: usize,
    pub cautions: usize,
    pub advisories: usize,
    pub unacknowledged: usize,
    pub hazards_active: usize,
    pub pireps_recent: usize,
    pub feeds: Vec<FeedLine>,
    pub engine_cycle_p99_ms: f64,
    pub top_alerts: Vec<AlertView>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct FeedLine {
    pub feed: String,
    pub condition: String,
    pub age_s: Option<i64>,
    pub provider: Option<String>,
    pub last_error: Option<String>,
}

pub fn feed_lines(feeds: &[FeedView]) -> Vec<FeedLine> {
    feeds
        .iter()
        .map(|f| FeedLine {
            feed: f.status.name.clone(),
            condition: format!("{:?}", f.condition).to_ascii_lowercase(),
            age_s: f.age_s,
            provider: f.status.provider.clone(),
            last_error: f.status.last_error.clone(),
        })
        .collect()
}

pub fn overview(store: &Store) -> Overview {
    let now = store.clock.now();
    let view = store.view();
    let idx = store.index();
    let count = |l: AlertLevel| view.alerts.iter().filter(|a| a.alert.level == l).count();
    Overview {
        mode: match &store.mode {
            Mode::Live => "live".into(),
            Mode::Replay { file, speed } => format!("replay of {file} at {speed}x"),
        },
        data_time: now,
        flights_tracked: view.flights.iter().filter(|a| !a.on_ground).count(),
        warnings: count(AlertLevel::Warning),
        cautions: count(AlertLevel::Caution),
        advisories: count(AlertLevel::Advisory),
        unacknowledged: view.alerts.iter().filter(|a| a.ack.is_none()).count(),
        hazards_active: idx.hazards().iter().filter(|h| h.active_at(now)).count(),
        pireps_recent: idx.pireps().len(),
        feeds: feed_lines(&store.health.view(now)),
        engine_cycle_p99_ms: store.latency().engine_cycle_ms.p99,
        top_alerts: view
            .alerts
            .iter()
            .take(10)
            .map(|a| alert_view(a, now))
            .collect(),
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Health {
    pub status: Condition,
    pub mode: Mode,
    pub data_time: Timestamp,
    pub uptime_s: u64,
    pub frames_applied: u64,
    pub flights: usize,
    pub ws_clients: usize,
    pub feeds: Vec<FeedView>,
    pub latency: LatencyReport,
}

pub fn health(store: &Store) -> Health {
    let now = store.clock.now();
    Health {
        status: store.health.overall(now),
        mode: store.mode.clone(),
        data_time: now,
        uptime_s: store.uptime_s(),
        frames_applied: store.frames_applied(),
        flights: store.view().flights.len(),
        ws_clients: store.client_count(),
        feeds: store.health.view(now),
        latency: store.latency(),
    }
}
