//! Route scoring: how much hazard does a planned route fly through, and is
//! there a nearby altitude or lateral offset that avoids it for less than
//! it costs in distance?

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::engine::{EngineConfig, HazardIndex};
use crate::geo::{LatLon, bearing_deg, destination, distance_nm, intermediate};
use crate::model::{HazardKind, Severity, Timestamp};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Airport {
    pub icao: String,
    pub iata: Option<String>,
    pub name: String,
    pub pos: LatLon,
    pub elev_ft: i32,
    pub large: bool,
}

static AIRPORTS: OnceLock<Vec<Airport>> = OnceLock::new();

/// US, Canadian and Mexican airports with scheduled service (from OurAirports).
pub fn airports() -> &'static [Airport] {
    AIRPORTS.get_or_init(|| {
        include_str!("../data/airports.csv")
            .lines()
            .skip(1)
            .filter_map(|line| {
                let f: Vec<&str> = line.split(',').collect();
                Some(Airport {
                    icao: f.first()?.to_string(),
                    iata: f.get(1).filter(|s| !s.is_empty()).map(|s| s.to_string()),
                    name: f.get(2)?.to_string(),
                    pos: LatLon::new(f.get(3)?.parse().ok()?, f.get(4)?.parse().ok()?),
                    elev_ft: f.get(5)?.parse().unwrap_or(0),
                    large: f.get(6) == Some(&"l"),
                })
            })
            .collect()
    })
}

/// Looks up an airport by ICAO (KDEN) or IATA (DEN) code.
pub fn find_airport(code: &str) -> Option<&'static Airport> {
    let c = code.trim().to_ascii_uppercase();
    airports().iter().find(|a| a.icao == c).or_else(|| {
        airports()
            .iter()
            .find(|a| a.iata.as_deref() == Some(c.as_str()))
    })
}

/// The nearest airport to `p`, preferring large ones within 25 nm.
pub fn nearest_airport(p: LatLon) -> Option<(&'static Airport, f64)> {
    airports()
        .iter()
        .map(|a| (a, distance_nm(p, a.pos)))
        .min_by(|x, y| {
            let bias = |(a, d): &(&Airport, f64)| if a.large { d - 25.0 } else { *d };
            bias(x).total_cmp(&bias(y))
        })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoutePlan {
    pub waypoints: Vec<LatLon>,
    pub cruise_alt_ft: i32,
    pub speed_kt: f64,
    pub depart: Timestamp,
    /// Feet per minute for the climb and descent profile.
    pub climb_fpm: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Exposure {
    /// Hazard id for area products, `pireps-{kind}` for pilot reports.
    pub source_id: String,
    pub label: String,
    pub kind: HazardKind,
    pub severity: Severity,
    pub enter_min: u32,
    pub exit_min: u32,
    pub minutes: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RouteScore {
    pub distance_nm: f64,
    pub duration_min: u32,
    pub cruise_alt_ft: i32,
    pub exposures: Vec<Exposure>,
    /// Severity-weighted minutes in hazards. 0 is a clean route.
    pub risk: f64,
    pub path: Vec<LatLon>,
}

fn weight(kind: HazardKind, sev: Severity) -> f64 {
    let base = match sev {
        Severity::Light => 0.2,
        Severity::Moderate => 1.0,
        Severity::Severe => 4.0,
    };
    match kind {
        HazardKind::Ash => base * 10.0,
        HazardKind::Convective => base * 3.0,
        _ => base,
    }
}

fn path_length(wps: &[LatLon]) -> f64 {
    wps.windows(2).map(|w| distance_nm(w[0], w[1])).sum()
}

/// The point `along_nm` into a polyline.
fn point_along(wps: &[LatLon], mut along_nm: f64) -> LatLon {
    for w in wps.windows(2) {
        let leg = distance_nm(w[0], w[1]);
        if along_nm <= leg || leg == 0.0 {
            return if leg == 0.0 {
                w[0]
            } else {
                intermediate(w[0], w[1], along_nm / leg)
            };
        }
        along_nm -= leg;
    }
    *wps.last().expect("route has waypoints")
}

pub fn score_route(plan: &RoutePlan, idx: &HazardIndex, cfg: &EngineConfig) -> RouteScore {
    let total = path_length(&plan.waypoints);
    let minutes = ((total / plan.speed_kt) * 60.0).ceil().max(1.0) as u32;
    let mut exposures: Vec<Exposure> = Vec::new();
    let mut path = Vec::with_capacity(minutes as usize + 1);

    for m in 0..=minutes {
        let along = (total * m as f64 / minutes as f64).min(total);
        let pos = point_along(&plan.waypoints, along);
        path.push(pos);
        let climb = plan.climb_fpm * m as f64;
        let descent = plan.climb_fpm * (minutes - m) as f64;
        let alt = (plan.cruise_alt_ft as f64).min(climb).min(descent).max(0.0) as i32;
        let t = plan.depart + i64::from(m) * 60;

        let mut mark = |id: &str, label: &str, kind: HazardKind, sev: Severity| match exposures
            .iter_mut()
            .find(|e| e.source_id == id)
        {
            Some(e) => {
                e.exit_min = m;
                e.minutes += 1;
                e.severity = e.severity.max(sev);
            }
            None => exposures.push(Exposure {
                source_id: id.to_string(),
                label: label.to_string(),
                kind,
                severity: sev,
                enter_min: m,
                exit_min: m,
                minutes: 1,
            }),
        };

        for h in idx.hazards_at(pos) {
            if h.kind.affects_enroute()
                && h.severity >= cfg.min_severity
                && h.active_at(t)
                && h.covers_altitude(alt)
            {
                mark(&h.id, &h.label, h.kind, h.severity);
            }
        }
        // Pilot reports describe the air now; trust them for the first two hours.
        if m <= 120 {
            for (_, r, _) in idx.pireps_near(pos, cfg.pirep_radius_nm) {
                let fresh = plan.depart - r.obs_time <= cfg.pirep_max_age_s;
                let near_alt = r
                    .alt_ft
                    .is_some_and(|a| (a - alt).abs() <= cfg.pirep_alt_band_ft);
                if !fresh || !near_alt {
                    continue;
                }
                if let Some(s) = r.turbulence.filter(|s| *s >= Severity::Moderate) {
                    mark(
                        "pireps-turbulence",
                        "PIREPs: turbulence",
                        HazardKind::Turbulence,
                        s,
                    );
                }
                if let Some(s) = r.icing.filter(|s| *s >= Severity::Moderate) {
                    mark("pireps-icing", "PIREPs: icing", HazardKind::Icing, s);
                }
            }
        }
    }

    let risk = exposures
        .iter()
        .map(|e| e.minutes as f64 * weight(e.kind, e.severity))
        .sum::<f64>();
    exposures.sort_by_key(|e| e.enter_min);
    RouteScore {
        distance_nm: (total * 10.0).round() / 10.0,
        duration_min: minutes,
        cruise_alt_ft: plan.cruise_alt_ft,
        exposures,
        risk: (risk * 10.0).round() / 10.0,
        path,
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RouteOption {
    /// "filed", "FL360", "north 80 nm", ...
    pub name: String,
    pub score: RouteScore,
    pub extra_nm: f64,
    pub extra_min: i32,
    /// Rough extra fuel for the added distance, at `fuel_lb_per_nm`.
    pub extra_fuel_lb: f64,
    /// Severity-weighted hazard minutes avoided compared with the filed route.
    pub risk_avoided: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RouteAdvice {
    pub filed: RouteScore,
    /// Every option scored, best first. The first entry is the recommendation.
    pub options: Vec<RouteOption>,
}

/// Scores the filed route, the same route 2,000 and 4,000 ft higher and
/// lower, and lateral doglegs up to 160 nm either side, then ranks them by
/// hazard avoided against fuel spent. A clean filed route is always the
/// answer when it's available: the tool never sends a flight long for nothing.
pub fn advise(
    plan: &RoutePlan,
    idx: &HazardIndex,
    cfg: &EngineConfig,
    fuel_lb_per_nm: f64,
) -> RouteAdvice {
    let filed = score_route(plan, idx, cfg);
    let base_nm = filed.distance_nm;
    let mut options = vec![RouteOption {
        name: "filed".into(),
        score: filed.clone(),
        extra_nm: 0.0,
        extra_min: 0,
        extra_fuel_lb: 0.0,
        risk_avoided: 0.0,
    }];

    let mut push = |name: String, p: &RoutePlan| {
        let s = score_route(p, idx, cfg);
        let extra_nm = ((s.distance_nm - base_nm) * 10.0).round() / 10.0;
        options.push(RouteOption {
            name,
            extra_min: s.duration_min as i32 - filed.duration_min as i32,
            extra_fuel_lb: (extra_nm.max(0.0) * fuel_lb_per_nm).round(),
            risk_avoided: ((filed.risk - s.risk) * 10.0).round() / 10.0,
            extra_nm,
            score: s,
        });
    };

    for dalt in [-4_000, -2_000, 2_000, 4_000] {
        let alt = plan.cruise_alt_ft + dalt;
        if !(18_000..=43_000).contains(&alt) {
            continue;
        }
        push(
            crate::engine::flight_level(alt),
            &RoutePlan {
                cruise_alt_ft: alt,
                ..plan.clone()
            },
        );
    }

    let (from, to) = (
        plan.waypoints[0],
        *plan.waypoints.last().expect("route has waypoints"),
    );
    let course = bearing_deg(from, to);
    let direct = distance_nm(from, to);
    if direct > 150.0 {
        for off in [40.0, 80.0, 120.0, 160.0] {
            for (side, sign) in [("right", 90.0), ("left", -90.0)] {
                let a = destination(intermediate(from, to, 1.0 / 3.0), course + sign, off);
                let b = destination(intermediate(from, to, 2.0 / 3.0), course + sign, off);
                push(
                    format!("{side} {off:.0} nm"),
                    &RoutePlan {
                        waypoints: vec![from, a, b, to],
                        ..plan.clone()
                    },
                );
            }
        }
    }

    // Each severity-weighted hazard minute is worth this many pounds of fuel
    // to avoid. Tuned so a 40 nm dogleg around 10 minutes of moderate chop wins
    // and a 300 nm detour around 2 minutes of it does not.
    const LB_PER_RISK_MINUTE: f64 = 60.0;
    let cost = |o: &RouteOption| o.score.risk * LB_PER_RISK_MINUTE + o.extra_fuel_lb;
    options.sort_by(|a, b| {
        cost(a)
            .total_cmp(&cost(b))
            .then_with(|| a.extra_nm.total_cmp(&b.extra_nm))
    });
    RouteAdvice { filed, options }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geo::Polygon;
    use crate::model::{Hazard, HazardSource};

    fn plan(from: &str, to: &str, alt: i32) -> RoutePlan {
        RoutePlan {
            waypoints: vec![
                find_airport(from).unwrap().pos,
                find_airport(to).unwrap().pos,
            ],
            cruise_alt_ft: alt,
            speed_kt: 450.0,
            depart: 0,
            climb_fpm: 2_000.0,
        }
    }

    #[test]
    fn airport_lookup_by_icao_and_iata() {
        assert_eq!(find_airport("kden").unwrap().icao, "KDEN");
        assert_eq!(find_airport("ORD").unwrap().icao, "KORD");
        assert!(find_airport("ZZZZ").is_none());
        assert!(airports().len() > 500);
        let (near, d) = nearest_airport(LatLon::new(39.85, -104.7)).unwrap();
        assert_eq!(near.icao, "KDEN");
        assert!(d < 5.0);
    }

    #[test]
    fn clean_route_scores_zero_and_stays_filed() {
        let advice = advise(
            &plan("KDEN", "KORD", 36_000),
            &HazardIndex::default(),
            &EngineConfig::default(),
            12.0,
        );
        assert_eq!(advice.filed.risk, 0.0);
        assert!(
            advice.filed.distance_nm > 760.0 && advice.filed.distance_nm < 780.0,
            "{}",
            advice.filed.distance_nm
        );
        assert_eq!(advice.options[0].name, "filed");
    }

    #[test]
    fn turbulence_band_at_cruise_suggests_a_different_level() {
        // Moderate turbulence FL340-FL380 over Nebraska and Iowa, right across DEN-ORD.
        let h = Hazard {
            id: "turb".into(),
            source: HazardSource::GAirmet,
            kind: HazardKind::Turbulence,
            severity: Severity::Moderate,
            floor_ft: 34_000,
            ceiling_ft: 38_000,
            area: Polygon::new(vec![
                LatLon::new(39.0, -101.0),
                LatLon::new(39.0, -92.0),
                LatLon::new(43.5, -92.0),
                LatLon::new(43.5, -101.0),
            ])
            .unwrap(),
            valid_from: -3600,
            valid_to: 6 * 3600,
            label: "G-AIRMET TANGO".into(),
            raw: None,
        };
        let idx = HazardIndex::build(vec![h], vec![]);
        let advice = advise(
            &plan("KDEN", "KORD", 36_000),
            &idx,
            &EngineConfig::default(),
            12.0,
        );
        assert!(advice.filed.risk > 30.0, "{}", advice.filed.risk);
        assert_eq!(advice.filed.exposures.len(), 1);
        let best = &advice.options[0];
        assert!(best.name.starts_with("FL"), "best was {}", best.name);
        assert_eq!(best.score.risk, 0.0);
        assert_eq!(best.extra_fuel_lb, 0.0);
    }

    #[test]
    fn samples_one_point_per_minute() {
        let idx = HazardIndex::default();
        let s = score_route(
            &plan("KLAX", "KSFO", 30_000),
            &idx,
            &EngineConfig::default(),
        );
        assert!((38..=41).contains(&s.duration_min), "{}", s.duration_min);
        assert_eq!(s.path.len() as u32, s.duration_min + 1);
    }
}
