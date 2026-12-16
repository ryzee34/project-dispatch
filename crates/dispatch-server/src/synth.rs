//! `dispatchd synth`: a synthetic recording for tests and offline development.
//!
//! Flights fly great circles between real hub airports, and a handful of
//! hazards sit across busy corridors, so every part of the pipeline has
//! something to do. Callsigns use the fictional "DSP" prefix and the
//! provider is "synthetic": nothing here pretends to be real traffic.

use std::path::Path;

use dispatch_core::geo::{Polygon, distance_nm, intermediate};
use dispatch_core::route::find_airport;
use dispatch_core::{
    Aircraft, Hazard, HazardKind, HazardSource, LatLon, Pirep, Severity, Timestamp,
};

use crate::frame::{Frame, Recorder};
use crate::ingest::default_areas;

const PAIRS: &[(&str, &str)] = &[
    ("KSFO", "KJFK"),
    ("KLAX", "KORD"),
    ("KSEA", "KATL"),
    ("KDEN", "KORD"),
    ("KDEN", "KDFW"),
    ("KLAS", "KMSP"),
    ("KPHX", "KDTW"),
    ("KSLC", "KATL"),
    ("KLAX", "KDEN"),
    ("KSFO", "KDFW"),
    ("KORD", "KMIA"),
    ("KJFK", "KLAX"),
    ("KBOS", "KDEN"),
    ("KATL", "KLAS"),
    ("KDFW", "KSEA"),
    ("KIAH", "KORD"),
    ("KMSP", "KPHX"),
    ("KDTW", "KDEN"),
    ("KMCO", "KSFO"),
    ("KEWR", "KIAH"),
    ("KCLT", "KDEN"),
    ("KSTL", "KLAX"),
    ("KMCI", "KSEA"),
    ("KAUS", "KJFK"),
    ("KSAN", "KORD"),
    ("KPDX", "KATL"),
    ("KBNA", "KLAS"),
    ("KDCA", "KDFW"),
    ("KPHL", "KPHX"),
    ("KMSY", "KDEN"),
];

struct Flight {
    hex: String,
    callsign: String,
    from: LatLon,
    to: LatLon,
    /// Fraction of the route flown at t0.
    f0: f64,
    speed_kt: f64,
    alt_ft: i32,
    type_code: &'static str,
}

fn poly(pts: &[(f64, f64)]) -> Polygon {
    Polygon::new(
        pts.iter()
            .map(|&(lat, lon)| LatLon::new(lat, lon))
            .collect(),
    )
    .expect("valid demo polygon")
}

pub fn hazards(t0: Timestamp) -> Vec<Hazard> {
    let h = |id: &str, source, kind, severity, floor, ceiling, area, label: &str| Hazard {
        id: id.into(),
        source,
        kind,
        severity,
        floor_ft: floor,
        ceiling_ft: ceiling,
        area,
        valid_from: t0 - 3600,
        valid_to: t0 + 4 * 3600,
        label: label.into(),
        raw: Some(format!("SYNTHETIC {label}")),
    };
    vec![
        h(
            "syn-turb-rockies",
            HazardSource::GAirmet,
            HazardKind::Turbulence,
            Severity::Moderate,
            30_000,
            41_000,
            poly(&[
                (42.5, -111.5),
                (43.0, -104.5),
                (38.0, -102.0),
                (36.5, -106.5),
                (38.0, -110.5),
            ]),
            "G-AIRMET TANGO TURB-HI",
        ),
        h(
            "syn-sev-turb",
            HazardSource::Sigmet,
            HazardKind::Turbulence,
            Severity::Severe,
            33_000,
            39_000,
            poly(&[(41.0, -100.0), (41.5, -95.5), (39.0, -94.5), (38.5, -99.0)]),
            "SIGMET NOVEMBER 2",
        ),
        h(
            "syn-conv-tx",
            HazardSource::ConvectiveSigmet,
            HazardKind::Convective,
            Severity::Severe,
            0,
            60_000,
            poly(&[(35.5, -99.0), (36.0, -96.5), (33.0, -95.0), (32.2, -97.0)]),
            "Convective SIGMET 44C",
        ),
        h(
            "syn-ice-lakes",
            HazardSource::GAirmet,
            HazardKind::Icing,
            Severity::Moderate,
            8_000,
            20_000,
            poly(&[(45.5, -90.0), (46.0, -83.0), (42.0, -82.0), (41.5, -88.5)]),
            "G-AIRMET ZULU ICE",
        ),
        h(
            "syn-ifr-ne",
            HazardSource::GAirmet,
            HazardKind::Ifr,
            Severity::Moderate,
            0,
            3_000,
            poly(&[(42.5, -75.0), (42.8, -70.5), (40.3, -72.0), (40.0, -75.5)]),
            "G-AIRMET SIERRA IFR",
        ),
    ]
}

pub fn pireps(t0: Timestamp) -> Vec<Pirep> {
    let p = |i: usize,
             lat: f64,
             lon: f64,
             fl: i32,
             tb: Option<Severity>,
             ic: Option<Severity>,
             typ: &str,
             mins_ago: i64| Pirep {
        id: format!("syn-p{i}"),
        pos: LatLon::new(lat, lon),
        alt_ft: Some(fl * 100),
        obs_time: t0 - mins_ago * 60,
        aircraft_type: Some(typ.into()),
        turbulence: tb,
        icing: ic,
        urgent: tb == Some(Severity::Severe),
        raw: format!("SYNTHETIC UA /FL{fl:03}/TP {typ}"),
    };
    use Severity::*;
    vec![
        p(1, 40.2, -106.0, 360, Some(Moderate), None, "B738", 12),
        p(2, 39.4, -104.0, 340, Some(Moderate), None, "A320", 25),
        p(3, 40.0, -97.0, 370, Some(Severe), None, "B752", 8),
        p(4, 34.0, -97.5, 240, Some(Moderate), None, "E75L", 30),
        p(5, 43.0, -86.0, 140, None, Some(Moderate), "CRJ9", 20),
        p(6, 37.0, -88.0, 350, Some(Light), None, "A321", 15),
    ]
}

fn flights() -> Vec<Flight> {
    let types = [
        "B738", "A320", "A321", "B39M", "B752", "A20N", "B772", "E75L",
    ];
    let mut out = Vec::new();
    for (i, (a, b)) in PAIRS.iter().enumerate() {
        let (from, to) = (
            find_airport(a).expect("pair airport").pos,
            find_airport(b).expect("pair airport").pos,
        );
        for k in 0..6 {
            let n = i * 6 + k;
            let dir = k % 2 == 0;
            out.push(Flight {
                hex: format!("{:06x}", 0xadf000 + n),
                callsign: format!("DSP{}", 100 + n * 7),
                from: if dir { from } else { to },
                to: if dir { to } else { from },
                f0: 0.08 + 0.16 * (k / 2) as f64 + 0.03 * (i % 4) as f64,
                speed_kt: 430.0 + ((n * 37) % 60) as f64,
                alt_ft: [32_000, 34_000, 35_000, 36_000, 37_000, 38_000, 39_000][(n * 3) % 7],
                type_code: types[n % types.len()],
            });
        }
    }
    out
}

pub fn frames(t0: Timestamp, minutes: i64, step_s: i64) -> Vec<Frame> {
    let areas = default_areas();
    let fleet = flights();
    let mut frames = vec![
        Frame::Hazards {
            t: t0,
            feed: "airsigmet".into(),
            hazards: hazards(t0)
                .into_iter()
                .filter(|h| h.source != HazardSource::GAirmet)
                .collect(),
        },
        Frame::Hazards {
            t: t0,
            feed: "gairmet".into(),
            hazards: hazards(t0)
                .into_iter()
                .filter(|h| h.source == HazardSource::GAirmet)
                .collect(),
        },
        Frame::Pireps {
            t: t0,
            pireps: pireps(t0),
        },
    ];
    let mut t = t0;
    while t <= t0 + minutes * 60 {
        let mut per_area: Vec<Vec<Aircraft>> = vec![Vec::new(); areas.len()];
        for (n, f) in fleet.iter().enumerate() {
            let total = distance_nm(f.from, f.to);
            let frac = f.f0 + f.speed_kt * ((t - t0) as f64 / 3600.0) / total;
            if frac >= 0.97 {
                continue;
            }
            let pos = intermediate(f.from, f.to, frac);
            let ahead = intermediate(f.from, f.to, (frac + 0.01).min(1.0));
            let Some(ai) = areas
                .iter()
                .enumerate()
                .filter(|(_, a)| distance_nm(a.center, pos) <= a.radius_nm)
                .min_by(|x, y| {
                    distance_nm(x.1.center, pos).total_cmp(&distance_nm(y.1.center, pos))
                })
                .map(|(i, _)| i)
            else {
                continue; // outside coverage, like the real thing
            };
            per_area[ai].push(Aircraft {
                hex: f.hex.clone(),
                callsign: Some(f.callsign.clone()),
                registration: None,
                type_code: Some(f.type_code.into()),
                pos,
                alt_ft: Some(f.alt_ft),
                on_ground: false,
                gs_kt: Some(f.speed_kt),
                track_deg: Some(dispatch_core::geo::bearing_deg(pos, ahead)),
                vrate_fpm: Some(0.0),
                selected_alt_ft: Some(f.alt_ft),
                squawk: Some(if n == 41 {
                    "7700".into()
                } else {
                    format!("{:04}", 1200 + n)
                }),
                seen_at: t - 1,
                source: "synthetic".into(),
            });
        }
        for (i, list) in per_area.into_iter().enumerate() {
            frames.push(Frame::Traffic {
                t: t + i as i64,
                area: areas[i].name.clone(),
                provider: "synthetic".into(),
                fallback: false,
                aircraft: list,
            });
        }
        t += step_s;
    }
    frames
}

pub fn write(out: &Path, t0: Timestamp, minutes: i64) -> anyhow::Result<usize> {
    let mut rec = Recorder::create(out)?;
    let fr = frames(t0, minutes, 30);
    for f in &fr {
        rec.write(f)?;
    }
    rec.finish()?;
    Ok(fr.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dispatch_core::engine::{EngineConfig, HazardIndex, evaluate};

    #[test]
    fn synthetic_picture_produces_alerts() {
        let t0 = 1_800_000_000;
        let fr = frames(t0, 2, 30);
        let traffic: Vec<Aircraft> = fr
            .iter()
            .filter_map(|f| match f {
                Frame::Traffic { t, aircraft, .. } if *t < t0 + 30 => Some(aircraft.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        assert!(traffic.len() > 100, "{}", traffic.len());
        let idx = HazardIndex::build(hazards(t0), pireps(t0));
        let alerts = evaluate(&traffic, &idx, t0, &EngineConfig::default());
        assert!(alerts.iter().any(|a| a.id.ends_with(":squawk")));
        assert!(alerts.iter().any(|a| a.id.ends_with(":syn-turb-rockies")));
        assert!(alerts.len() >= 5, "{}", alerts.len());
    }
}
