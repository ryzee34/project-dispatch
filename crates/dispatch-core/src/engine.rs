//! The alert engine: project every airborne flight forward along its current
//! track and flag the hazards it will fly into.
//!
//! The work per cycle is O(flights x samples x hazards nearby). Hazard
//! outlines and PIREPs live in R-trees keyed by bounding box, so a sample
//! point only does exact polygon tests against the few areas whose boxes
//! contain it. Flights are independent, so the cycle runs on rayon.

use rayon::prelude::*;
use rstar::primitives::{GeomWithData, Rectangle};
use rstar::{AABB, RTree};
use serde::{Deserialize, Serialize};

use crate::geo::{BBox, LatLon, destination, distance_nm};
use crate::model::{Aircraft, Hazard, HazardKind, HazardSource, Pirep, Severity, Timestamp};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EngineConfig {
    /// How far ahead to project each flight.
    pub horizon_min: u32,
    /// Spacing of the projected samples.
    pub step_min: u32,
    /// Ignore area products weaker than this.
    pub min_severity: Severity,
    /// A PIREP counts if the projected path passes within this distance...
    pub pirep_radius_nm: f64,
    /// ...and this many feet of the reported altitude...
    pub pirep_alt_band_ft: i32,
    /// ...and the report is no older than this.
    pub pirep_max_age_s: i64,
    /// Positions older than this are too stale to project.
    pub max_position_age_s: i64,
    /// Vertical rates are assumed to level off after this many minutes.
    pub max_vertical_min: f64,
    /// Below this groundspeed a target is treated as stationary.
    pub min_projection_kt: f64,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            horizon_min: 30,
            step_min: 1,
            min_severity: Severity::Moderate,
            pirep_radius_nm: 30.0,
            pirep_alt_band_ft: 4000,
            pirep_max_age_s: 90 * 60,
            max_position_age_s: 120,
            max_vertical_min: 8.0,
            min_projection_kt: 60.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertLevel {
    Advisory = 1,
    Caution = 2,
    Warning = 3,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AlertCause {
    /// The projected path enters a SIGMET, AIRMET or G-AIRMET area.
    Area {
        hazard_id: String,
        source: HazardSource,
        label: String,
    },
    /// The projected path passes recent pilot reports of the hazard.
    Pireps {
        count: usize,
        nearest_nm: f64,
        newest_age_min: i64,
    },
    /// The crew is squawking an emergency code.
    Squawk { code: String, meaning: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Alert {
    /// `{hex}:{cause key}`: stable across cycles while the same cause applies.
    pub id: String,
    pub hex: String,
    pub callsign: Option<String>,
    pub kind: HazardKind,
    pub severity: Severity,
    pub level: AlertLevel,
    /// Minutes until the flight reaches the hazard. 0 means it is in it now.
    pub eta_min: u32,
    /// Where the projected path first meets the hazard.
    pub entry: LatLon,
    pub entry_alt_ft: i32,
    pub cause: AlertCause,
    pub summary: String,
}

impl Alert {
    /// Sort key: most urgent first.
    pub fn urgency(
        &self,
    ) -> (
        std::cmp::Reverse<AlertLevel>,
        u32,
        std::cmp::Reverse<Severity>,
    ) {
        (
            std::cmp::Reverse(self.level),
            self.eta_min,
            std::cmp::Reverse(self.severity),
        )
    }
}

/// One projected sample of a flight's path.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PathPoint {
    pub minute: u32,
    pub pos: LatLon,
    pub alt_ft: i32,
}

/// Dead-reckons a flight along its current track and groundspeed, starting
/// from where it was at `seen_at` and moved forward to `now`. Climbs and
/// descents continue at the current rate for a few minutes, then level off.
pub fn project(ac: &Aircraft, now: Timestamp, cfg: &EngineConfig) -> Vec<PathPoint> {
    let Some(alt0) = ac.alt_ft else {
        return Vec::new();
    };
    let lag_min = ((now - ac.seen_at).max(0) as f64) / 60.0;
    let moving =
        matches!((ac.gs_kt, ac.track_deg), (Some(gs), Some(_)) if gs >= cfg.min_projection_kt);
    let gs = ac.gs_kt.unwrap_or(0.0);
    let trk = ac.track_deg.unwrap_or(0.0);
    let vr = ac.vrate_fpm.unwrap_or(0.0);
    let steps = if moving {
        cfg.horizon_min / cfg.step_min.max(1)
    } else {
        0
    };
    (0..=steps)
        .map(|i| {
            let minute = i * cfg.step_min;
            let t = lag_min + minute as f64;
            let pos = if moving {
                destination(ac.pos, trk, gs * t / 60.0)
            } else {
                ac.pos
            };
            let mut alt = alt0 as f64 + vr * t.min(cfg.max_vertical_min);
            if let Some(sel) = ac.selected_alt_ft.map(f64::from) {
                let a0 = alt0 as f64;
                // Climbing toward a higher selected altitude, or descending
                // toward a lower one: stop there.
                if (vr > 0.0 && sel > a0) || (vr < 0.0 && sel < a0) {
                    alt = if vr > 0.0 { alt.min(sel) } else { alt.max(sel) };
                }
            }
            PathPoint {
                minute,
                pos,
                alt_ft: alt.clamp(0.0, 50_000.0).round() as i32,
            }
        })
        .collect()
}

type BoxEntry = GeomWithData<Rectangle<[f64; 2]>, usize>;
type PointEntry = GeomWithData<[f64; 2], usize>;

/// The hazards and PIREPs in force, indexed for point queries.
#[derive(Default)]
pub struct HazardIndex {
    hazards: Vec<Hazard>,
    pireps: Vec<Pirep>,
    hazard_tree: RTree<BoxEntry>,
    pirep_tree: RTree<PointEntry>,
}

impl HazardIndex {
    pub fn build(hazards: Vec<Hazard>, pireps: Vec<Pirep>) -> Self {
        let boxes = hazards
            .iter()
            .enumerate()
            .map(|(i, h)| {
                let b = h.area.bbox();
                GeomWithData::new(
                    Rectangle::from_corners([b.min_lon, b.min_lat], [b.max_lon, b.max_lat]),
                    i,
                )
            })
            .collect();
        let points = pireps
            .iter()
            .enumerate()
            .map(|(i, p)| GeomWithData::new([p.pos.lon, p.pos.lat], i))
            .collect();
        Self {
            hazard_tree: RTree::bulk_load(boxes),
            pirep_tree: RTree::bulk_load(points),
            hazards,
            pireps,
        }
    }

    pub fn hazards(&self) -> &[Hazard] {
        &self.hazards
    }

    pub fn pireps(&self) -> &[Pirep] {
        &self.pireps
    }

    pub fn hazard(&self, id: &str) -> Option<&Hazard> {
        self.hazards.iter().find(|h| h.id == id)
    }

    /// Indices of hazards whose bounding box overlaps `b`.
    pub fn hazards_overlapping(&self, b: BBox) -> Vec<usize> {
        let env = AABB::from_corners([b.min_lon, b.min_lat], [b.max_lon, b.max_lat]);
        self.hazard_tree
            .locate_in_envelope_intersecting(env)
            .map(|e| e.data)
            .collect()
    }

    /// Indices of PIREPs inside `b`.
    pub fn pireps_within(&self, b: BBox) -> Vec<usize> {
        let env = AABB::from_corners([b.min_lon, b.min_lat], [b.max_lon, b.max_lat]);
        self.pirep_tree
            .locate_in_envelope(env)
            .map(|e| e.data)
            .collect()
    }

    /// Area hazards whose outline contains `p`.
    pub fn hazards_at(&self, p: LatLon) -> impl Iterator<Item = &Hazard> {
        self.hazard_tree
            .locate_all_at_point([p.lon, p.lat])
            .map(|e| &self.hazards[e.data])
            .filter(move |h| h.area.contains(p))
    }

    /// PIREPs within `radius_nm` of `p`.
    pub fn pireps_near(
        &self,
        p: LatLon,
        radius_nm: f64,
    ) -> impl Iterator<Item = (usize, &Pirep, f64)> {
        let dlat = radius_nm / 60.0;
        let dlon = radius_nm / (60.0 * p.lat.to_radians().cos().max(0.05));
        let env = AABB::from_corners([p.lon - dlon, p.lat - dlat], [p.lon + dlon, p.lat + dlat]);
        self.pirep_tree
            .locate_in_envelope(env)
            .map(move |e| {
                (
                    e.data,
                    &self.pireps[e.data],
                    distance_nm(p, self.pireps[e.data].pos),
                )
            })
            .filter(move |(_, _, d)| *d <= radius_nm)
    }
}

fn level_for(kind: HazardKind, severity: Severity, eta: u32) -> AlertLevel {
    match (kind, severity) {
        (HazardKind::Convective, _) if eta <= 10 => AlertLevel::Warning,
        (HazardKind::Ash, _) => AlertLevel::Warning,
        (_, Severity::Severe) if eta <= 20 => AlertLevel::Warning,
        (HazardKind::Convective, _) | (_, Severity::Severe) => AlertLevel::Caution,
        (_, Severity::Moderate) if eta <= 15 => AlertLevel::Caution,
        _ => AlertLevel::Advisory,
    }
}

/// PIREPs of one hazard kind along a projected path.
struct PirepHit {
    kind: HazardKind,
    /// The first sample that passed a report.
    first: PathPoint,
    worst: Severity,
    /// (index into the PIREP list, closest approach in nm)
    reports: Vec<(usize, f64)>,
}

/// Every alert for one flight, most urgent first.
pub fn assess(ac: &Aircraft, idx: &HazardIndex, now: Timestamp, cfg: &EngineConfig) -> Vec<Alert> {
    if ac.on_ground || now - ac.seen_at > cfg.max_position_age_s {
        return Vec::new();
    }
    let mut alerts: Vec<Alert> = Vec::new();
    let name = ac.label().to_string();

    if let Some(meaning) = ac.emergency_squawk() {
        let code = ac.squawk.clone().unwrap_or_default();
        alerts.push(Alert {
            id: format!("{}:squawk", ac.hex),
            hex: ac.hex.clone(),
            callsign: ac.callsign.clone(),
            kind: HazardKind::Other,
            severity: Severity::Severe,
            level: AlertLevel::Warning,
            eta_min: 0,
            entry: ac.pos,
            entry_alt_ft: ac.alt_ft.unwrap_or(0),
            summary: format!("{name} is squawking {code} ({meaning})"),
            cause: AlertCause::Squawk {
                code,
                meaning: meaning.to_string(),
            },
        });
    }

    let path = project(ac, now, cfg);
    let positions: Vec<LatLon> = path.iter().map(|p| p.pos).collect();
    let Some(path_box) = BBox::of(&positions) else {
        return alerts;
    };
    // One tree query per flight for each layer, then exact tests against the
    // few candidates near the path. Most flights have no candidates at all
    // and cost nothing past this point.
    let area_candidates = idx.hazards_overlapping(path_box);
    let pirep_candidates = idx.pireps_within(path_box.expanded_nm(cfg.pirep_radius_nm));
    if area_candidates.is_empty() && pirep_candidates.is_empty() {
        return alerts;
    }
    // Area products: the first sample inside each one wins.
    let mut seen_area: Vec<&str> = Vec::new();
    // PIREPs, grouped per hazard kind.
    let mut pirep_hits: Vec<PirepHit> = Vec::new();

    for pt in &path {
        let t = now + i64::from(pt.minute) * 60;
        for h in area_candidates.iter().map(|&i| &idx.hazards[i]) {
            if !h.area.contains(pt.pos)
                || seen_area.contains(&h.id.as_str())
                || !h.kind.affects_enroute()
                || h.severity < cfg.min_severity
                || !h.active_at(t)
                || !h.covers_altitude(pt.alt_ft)
            {
                continue;
            }
            seen_area.push(&h.id);
            let level = level_for(h.kind, h.severity, pt.minute);
            alerts.push(Alert {
                id: format!("{}:{}", ac.hex, h.id),
                hex: ac.hex.clone(),
                callsign: ac.callsign.clone(),
                kind: h.kind,
                severity: h.severity,
                level,
                eta_min: pt.minute,
                entry: pt.pos,
                entry_alt_ft: pt.alt_ft,
                summary: if pt.minute == 0 {
                    format!(
                        "{name} is inside {} ({} {}) at {}",
                        h.label,
                        h.severity.as_str(),
                        h.kind.words(),
                        flight_level(pt.alt_ft)
                    )
                } else {
                    format!(
                        "{name} reaches {} ({} {}) in {} min at {}",
                        h.label,
                        h.severity.as_str(),
                        h.kind.words(),
                        pt.minute,
                        flight_level(pt.alt_ft)
                    )
                },
                cause: AlertCause::Area {
                    hazard_id: h.id.clone(),
                    source: h.source,
                    label: h.label.clone(),
                },
            });
        }

        for &idx_of in &pirep_candidates {
            let r = &idx.pireps[idx_of];
            let d = distance_nm(pt.pos, r.pos);
            if d > cfg.pirep_radius_nm || now - r.obs_time > cfg.pirep_max_age_s {
                continue;
            }
            let Some(ralt) = r.alt_ft else { continue };
            if (ralt - pt.alt_ft).abs() > cfg.pirep_alt_band_ft {
                continue;
            }
            for (kind, sev) in [
                (HazardKind::Turbulence, r.turbulence),
                (HazardKind::Icing, r.icing),
            ] {
                let Some(sev) = sev.filter(|s| *s >= Severity::Moderate) else {
                    continue;
                };
                match pirep_hits.iter_mut().find(|h| h.kind == kind) {
                    Some(hit) => {
                        hit.worst = hit.worst.max(sev);
                        if let Some(e) = hit.reports.iter_mut().find(|(i, _)| *i == idx_of) {
                            e.1 = e.1.min(d);
                        } else {
                            hit.reports.push((idx_of, d));
                        }
                    }
                    None => pirep_hits.push(PirepHit {
                        kind,
                        first: *pt,
                        worst: sev,
                        reports: vec![(idx_of, d)],
                    }),
                }
            }
        }
    }

    for PirepHit {
        kind,
        first: pt,
        worst: sev,
        reports,
    } in pirep_hits
    {
        let nearest = reports
            .iter()
            .map(|(_, d)| *d)
            .fold(f64::INFINITY, f64::min);
        let newest_age_min = reports
            .iter()
            .filter_map(|(i, _)| idx.pireps.get(*i))
            .map(|p| (now - p.obs_time) / 60)
            .min()
            .unwrap_or(0);
        let count = reports.len();
        alerts.push(Alert {
            id: format!("{}:pirep-{}", ac.hex, kind.as_str()),
            hex: ac.hex.clone(),
            callsign: ac.callsign.clone(),
            kind,
            severity: sev,
            level: level_for(kind, sev, pt.minute),
            eta_min: pt.minute,
            entry: pt.pos,
            entry_alt_ft: pt.alt_ft,
            summary: format!(
                "{name} {} {count} pilot report{} of {} {} near {}{}",
                if pt.minute == 0 {
                    "is passing"
                } else {
                    "passes"
                },
                if count == 1 { "" } else { "s" },
                sev.as_str(),
                kind.words(),
                flight_level(pt.alt_ft),
                if pt.minute == 0 {
                    String::new()
                } else {
                    format!(" in {} min", pt.minute)
                },
            ),
            cause: AlertCause::Pireps {
                count,
                nearest_nm: (nearest * 10.0).round() / 10.0,
                newest_age_min,
            },
        });
    }

    alerts.sort_by_key(Alert::urgency);
    alerts
}

/// All alerts for all flights, most urgent first.
/// Generic over how the caller holds aircraft (`Aircraft`, `Arc<Aircraft>`).
pub fn evaluate<A>(
    traffic: &[A],
    idx: &HazardIndex,
    now: Timestamp,
    cfg: &EngineConfig,
) -> Vec<Alert>
where
    A: std::borrow::Borrow<Aircraft> + Sync,
{
    let mut all: Vec<Alert> = traffic
        .par_iter()
        .flat_map_iter(|ac| assess(ac.borrow(), idx, now, cfg))
        .collect();
    all.sort_by(|a, b| a.urgency().cmp(&b.urgency()).then_with(|| a.id.cmp(&b.id)));
    all
}

pub fn flight_level(alt_ft: i32) -> String {
    if alt_ft >= 18_000 {
        format!("FL{:03}", (alt_ft + 50) / 100)
    } else {
        format!("{alt_ft} ft")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geo::Polygon;

    pub(crate) fn aircraft(lat: f64, lon: f64, alt: i32, gs: f64, trk: f64) -> Aircraft {
        Aircraft {
            hex: "a1b2c3".into(),
            callsign: Some("DAL123".into()),
            registration: None,
            type_code: Some("B739".into()),
            pos: LatLon::new(lat, lon),
            alt_ft: Some(alt),
            on_ground: false,
            gs_kt: Some(gs),
            track_deg: Some(trk),
            vrate_fpm: Some(0.0),
            selected_alt_ft: None,
            squawk: None,
            seen_at: 1_000,
            source: "test".into(),
        }
    }

    pub(crate) fn box_hazard(
        id: &str,
        kind: HazardKind,
        sev: Severity,
        lat: (f64, f64),
        lon: (f64, f64),
    ) -> Hazard {
        Hazard {
            id: id.into(),
            source: HazardSource::Sigmet,
            kind,
            severity: sev,
            floor_ft: 20_000,
            ceiling_ft: 40_000,
            area: Polygon::new(vec![
                LatLon::new(lat.0, lon.0),
                LatLon::new(lat.0, lon.1),
                LatLon::new(lat.1, lon.1),
                LatLon::new(lat.1, lon.0),
            ])
            .unwrap(),
            valid_from: 0,
            valid_to: 100_000,
            label: format!("SIGMET {id}"),
            raw: None,
        }
    }

    #[test]
    fn projects_east_at_480_kt() {
        let ac = aircraft(40.0, -100.0, 35_000, 480.0, 90.0);
        let path = project(&ac, 1_000, &EngineConfig::default());
        assert_eq!(path.len(), 31);
        let last = path.last().unwrap();
        assert!((distance_nm(ac.pos, last.pos) - 240.0).abs() < 0.5);
        assert!(last.pos.lon > -100.0);
    }

    #[test]
    fn projection_catches_up_on_stale_positions() {
        let ac = aircraft(40.0, -100.0, 35_000, 480.0, 90.0);
        let path = project(&ac, 1_060, &EngineConfig::default());
        assert!(
            (distance_nm(ac.pos, path[0].pos) - 8.0).abs() < 0.1,
            "a minute old fix has moved 8 nm"
        );
    }

    #[test]
    fn climbs_level_off() {
        let mut ac = aircraft(40.0, -100.0, 20_000, 400.0, 90.0);
        ac.vrate_fpm = Some(2_000.0);
        let cfg = EngineConfig::default();
        let path = project(&ac, 1_000, &cfg);
        assert_eq!(path[5].alt_ft, 30_000);
        assert_eq!(
            path[30].alt_ft,
            20_000 + (2_000.0 * cfg.max_vertical_min) as i32
        );
    }

    #[test]
    fn climbs_stop_at_the_selected_altitude() {
        let mut ac = aircraft(40.0, -100.0, 20_000, 400.0, 90.0);
        ac.vrate_fpm = Some(2_000.0);
        ac.selected_alt_ft = Some(24_000);
        let path = project(&ac, 1_000, &EngineConfig::default());
        assert_eq!(path[1].alt_ft, 22_000);
        assert_eq!(path[5].alt_ft, 24_000);
        assert_eq!(path[30].alt_ft, 24_000);
    }

    #[test]
    fn flags_hazard_ahead_with_eta() {
        // 480 kt east = 8 nm/min = ~0.1 deg lon per min at 40N. Box starts 1 deg east.
        let ac = aircraft(40.0, -100.0, 35_000, 480.0, 90.0);
        let idx = HazardIndex::build(
            vec![box_hazard(
                "T1",
                HazardKind::Turbulence,
                Severity::Severe,
                (39.5, 40.5),
                (-99.0, -98.0),
            )],
            vec![],
        );
        let alerts = assess(&ac, &idx, 1_000, &EngineConfig::default());
        assert_eq!(alerts.len(), 1);
        let a = &alerts[0];
        assert_eq!(a.id, "a1b2c3:T1");
        assert!((5..=7).contains(&a.eta_min), "eta {}", a.eta_min);
        assert_eq!(a.level, AlertLevel::Warning);
    }

    #[test]
    fn ignores_hazard_behind_below_or_expired() {
        let ac = aircraft(40.0, -100.0, 35_000, 480.0, 90.0);
        let mut low = box_hazard(
            "LOW",
            HazardKind::Icing,
            Severity::Moderate,
            (39.5, 40.5),
            (-99.5, -98.5),
        );
        low.ceiling_ft = 18_000;
        let mut old = box_hazard(
            "OLD",
            HazardKind::Turbulence,
            Severity::Moderate,
            (39.5, 40.5),
            (-99.5, -98.5),
        );
        old.valid_to = 900;
        let behind = box_hazard(
            "BEHIND",
            HazardKind::Turbulence,
            Severity::Severe,
            (39.5, 40.5),
            (-102.0, -101.0),
        );
        let light = box_hazard(
            "LIGHT",
            HazardKind::Turbulence,
            Severity::Light,
            (39.5, 40.5),
            (-99.5, -98.5),
        );
        let ifr = box_hazard(
            "IFR",
            HazardKind::Ifr,
            Severity::Moderate,
            (39.5, 40.5),
            (-99.5, -98.5),
        );
        let idx = HazardIndex::build(vec![low, old, behind, light, ifr], vec![]);
        assert!(assess(&ac, &idx, 1_000, &EngineConfig::default()).is_empty());
    }

    #[test]
    fn hazard_that_starts_later_is_caught_when_it_becomes_active() {
        let ac = aircraft(40.0, -100.0, 35_000, 480.0, 90.0);
        let mut later = box_hazard(
            "L",
            HazardKind::Turbulence,
            Severity::Moderate,
            (39.5, 40.5),
            (-99.9, -97.0),
        );
        later.valid_from = 1_000 + 10 * 60;
        let idx = HazardIndex::build(vec![later], vec![]);
        let alerts = assess(&ac, &idx, 1_000, &EngineConfig::default());
        assert_eq!(alerts[0].eta_min, 10);
    }

    #[test]
    fn groups_pireps_on_the_path() {
        let ac = aircraft(40.0, -100.0, 35_000, 480.0, 90.0);
        let rep = |id: &str, lon: f64, alt: i32, tb: Option<Severity>| Pirep {
            id: id.into(),
            pos: LatLon::new(40.1, lon),
            alt_ft: Some(alt),
            obs_time: 500,
            aircraft_type: Some("A320".into()),
            turbulence: tb,
            icing: None,
            urgent: false,
            raw: String::new(),
        };
        let idx = HazardIndex::build(
            vec![],
            vec![
                rep("p1", -99.0, 34_000, Some(Severity::Moderate)),
                rep("p2", -98.8, 36_000, Some(Severity::Severe)),
                rep("p3", -98.9, 24_000, Some(Severity::Severe)), // far below
                rep("p4", -98.9, 35_000, Some(Severity::Light)),  // too light
            ],
        );
        let alerts = assess(&ac, &idx, 1_000, &EngineConfig::default());
        assert_eq!(alerts.len(), 1);
        let a = &alerts[0];
        assert_eq!(a.id, "a1b2c3:pirep-turbulence");
        assert_eq!(a.severity, Severity::Severe);
        match &a.cause {
            AlertCause::Pireps { count, .. } => assert_eq!(*count, 2),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn emergency_squawk_is_a_warning() {
        let mut ac = aircraft(40.0, -100.0, 35_000, 480.0, 90.0);
        ac.squawk = Some("7700".into());
        let alerts = assess(
            &ac,
            &HazardIndex::default(),
            1_000,
            &EngineConfig::default(),
        );
        assert_eq!(alerts[0].level, AlertLevel::Warning);
        assert!(alerts[0].summary.contains("7700"));
    }

    #[test]
    fn skips_ground_and_stale_targets() {
        let idx = HazardIndex::build(
            vec![box_hazard(
                "T",
                HazardKind::Turbulence,
                Severity::Severe,
                (39.0, 41.0),
                (-101.0, -99.0),
            )],
            vec![],
        );
        let mut ground = aircraft(40.0, -100.0, 35_000, 0.0, 90.0);
        ground.on_ground = true;
        assert!(assess(&ground, &idx, 1_000, &EngineConfig::default()).is_empty());
        let stale = aircraft(40.0, -100.0, 35_000, 480.0, 90.0);
        assert!(assess(&stale, &idx, 1_000 + 600, &EngineConfig::default()).is_empty());
    }

    #[test]
    fn evaluate_sorts_by_urgency() {
        let a = aircraft(40.0, -100.0, 35_000, 480.0, 90.0);
        let mut b = aircraft(40.0, -100.0, 35_000, 480.0, 90.0);
        b.hex = "ffffff".into();
        b.squawk = Some("7600".into());
        let idx = HazardIndex::build(
            vec![box_hazard(
                "M",
                HazardKind::Turbulence,
                Severity::Moderate,
                (39.5, 40.5),
                (-98.0, -97.0),
            )],
            vec![],
        );
        let out = evaluate(&[a, b], &idx, 1_000, &EngineConfig::default());
        assert_eq!(out[0].id, "ffffff:squawk");
        assert!(out.windows(2).all(|w| w[0].urgency() <= w[1].urgency()));
    }
}
