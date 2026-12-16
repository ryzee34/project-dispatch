//! Parsers for the Aviation Weather Center Data API (aviationweather.gov/api/data).
//!
//! Field names follow the JSON the API returns. Values go through
//! [`crate::lenient`] because the API has changed types before (the 2025
//! redesign dropped and renamed fields), and a dispatcher tool that throws
//! away every SIGMET because one altitude turned into a string is worse than
//! one that skips that altitude.

use dispatch_core::geo::Polygon;
use dispatch_core::{
    FlightCategory, Hazard, HazardKind, HazardSource, LatLon, Metar, Pirep, Severity,
};
use serde_json::Value;

use crate::lenient::{altitude_ft, int, num, stable_id, string, time};
use crate::{ParseError, Parsed};

fn records(v: &Value) -> Result<&[Value], ParseError> {
    match v {
        Value::Array(a) => Ok(a),
        Value::Object(o) => match o.get("data").or_else(|| o.get("features")) {
            Some(Value::Array(a)) => Ok(a),
            _ => Err(ParseError::Shape("expected an array of records")),
        },
        _ => Err(ParseError::Shape("expected an array of records")),
    }
}

/// Reads `[{lat, lon}, ...]`, `[[lat, lon], ...]` or `"lat,lon;lat,lon"`.
fn coords(v: Option<&Value>) -> Option<Vec<LatLon>> {
    let pts: Vec<LatLon> = match v? {
        Value::Array(a) => a
            .iter()
            .filter_map(|p| match p {
                Value::Object(_) => Some(LatLon::new(num(p.get("lat"))?, num(p.get("lon"))?)),
                Value::Array(xy) => Some(LatLon::new(num(xy.first())?, num(xy.get(1))?)),
                _ => None,
            })
            .collect(),
        Value::String(s) => s
            .split(';')
            .filter_map(|pair| {
                let (a, b) = pair.split_once(',')?;
                Some(LatLon::new(a.trim().parse().ok()?, b.trim().parse().ok()?))
            })
            .collect(),
        _ => return None,
    };
    (pts.len() >= 3).then_some(pts)
}

fn hazard_kind(word: &str) -> HazardKind {
    let w = word.to_ascii_uppercase();
    match w.as_str() {
        s if s.starts_with("TURB") => HazardKind::Turbulence,
        s if s.starts_with("ICE") || s.starts_with("ICING") => HazardKind::Icing,
        s if s.starts_with("CONV") || s == "TS" => HazardKind::Convective,
        "IFR" => HazardKind::Ifr,
        s if s.starts_with("MTN") || s.starts_with("MT_") || s.starts_with("MT ") => {
            HazardKind::MountainObscuration
        }
        s if s.contains("ASH") || s == "VA" => HazardKind::Ash,
        "LLWS" | "WS" => HazardKind::WindShear,
        "SFC_WND" | "SFC WND" => HazardKind::SurfaceWind,
        _ => HazardKind::Other,
    }
}

/// `/api/data/airsigmet?format=json`: domestic SIGMETs, convective SIGMETs
/// and AIRMETs.
///
/// Severity: a SIGMET exists only for severe turbulence, severe icing,
/// volcanic ash or (convective SIGMET) thunderstorms that imply severe
/// turbulence and icing; an AIRMET is the moderate tier. When the record
/// carries a readable intensity word, that wins.
pub fn parse_airsigmet(body: &[u8]) -> Result<Parsed<Hazard>, ParseError> {
    let v: Value = serde_json::from_slice(body)?;
    let recs = records(&v)?;
    let mut out = Parsed::with_capacity(recs.len());
    for r in recs {
        match airsigmet(r) {
            Some(h) => out.items.push(h),
            None => out.skipped += 1,
        }
    }
    Ok(out)
}

fn airsigmet(r: &Value) -> Option<Hazard> {
    let kind_word = string(r.get("airSigmetType"))
        .unwrap_or_default()
        .to_ascii_uppercase();
    if kind_word.contains("OUTLOOK") {
        return None;
    }
    let hazard_word = string(r.get("hazard")).unwrap_or_default();
    let mut kind = hazard_kind(&hazard_word);
    let source = if kind_word.contains("CONVECTIVE") || kind == HazardKind::Convective {
        kind = HazardKind::Convective;
        HazardSource::ConvectiveSigmet
    } else if kind_word.contains("AIRMET") {
        HazardSource::Airmet
    } else {
        HazardSource::Sigmet
    };
    let default_sev = if source == HazardSource::Airmet {
        Severity::Moderate
    } else {
        Severity::Severe
    };
    let severity = string(r.get("severity"))
        .filter(|s| s.chars().any(|c| c.is_ascii_alphabetic()))
        .and_then(|s| Severity::parse_intensity(&s))
        .unwrap_or(default_sev);

    let alt = |k: &str| altitude_ft(r.get(k), 1000.0);
    let floor = [
        alt("altitudeLow1"),
        alt("altitudeLow2"),
        alt("minFt"),
        alt("base"),
    ]
    .into_iter()
    .flatten()
    .min()
    .unwrap_or(0);
    let mut ceiling = [
        alt("altitudeHi1"),
        alt("altitudeHi2"),
        alt("maxFt"),
        alt("top"),
    ]
    .into_iter()
    .flatten()
    .max()
    .unwrap_or(60_000);
    if source == HazardSource::ConvectiveSigmet {
        // The reported altitude is the storm tops, and nobody clears a line of
        // storms by a few hundred feet: keep a 5,000 ft overflight buffer.
        // Tops at or above FL450 ("TOPS ABV FL450") cover everything.
        ceiling = if ceiling >= 45_000 {
            60_000
        } else {
            ceiling + 5_000
        };
    }
    if ceiling <= floor {
        ceiling = 60_000;
    }

    let area = Polygon::new(coords(r.get("coords"))?).ok()?;
    let valid_from = time(r.get("validTimeFrom")).or_else(|| time(r.get("receiptTime")))?;
    let valid_to = time(r.get("validTimeTo")).unwrap_or(valid_from + 2 * 3600);
    let raw = string(r.get("rawAirSigmet"));
    let series = string(r.get("seriesId")).unwrap_or_default();
    let alpha = string(r.get("alphaChar")).unwrap_or_default();
    let icao = string(r.get("icaoId")).unwrap_or_default();
    let id = string(r.get("airSigmetId"))
        .map(|i| format!("as-{i}"))
        .unwrap_or_else(|| {
            format!(
                "as-{}",
                stable_id(&[
                    &icao,
                    &series,
                    &alpha,
                    &kind_word,
                    &hazard_word,
                    &valid_from.to_string(),
                    raw.as_deref().unwrap_or("")
                ])
            )
        });
    let label = match source {
        HazardSource::ConvectiveSigmet => format!("Convective SIGMET {series}").trim().to_string(),
        HazardSource::Airmet => format!("AIRMET {}", hazard_word.to_ascii_uppercase()),
        _ => format!(
            "SIGMET {alpha}{}{series}",
            if alpha.is_empty() { "" } else { " " }
        )
        .trim()
        .to_string(),
    };
    Some(Hazard {
        id,
        source,
        kind,
        severity,
        floor_ft: floor,
        ceiling_ft: ceiling,
        area,
        valid_from,
        valid_to,
        label,
        raw,
    })
}

/// `/api/data/gairmet?format=json`: graphical AIRMET snapshots, one per
/// hazard per forecast hour (0, 3, 6...). Each snapshot is treated as valid
/// for 90 minutes either side of its valid time, which tiles the forecast.
pub fn parse_gairmet(body: &[u8]) -> Result<Parsed<Hazard>, ParseError> {
    let v: Value = serde_json::from_slice(body)?;
    let recs = records(&v)?;
    let mut out = Parsed::with_capacity(recs.len());
    for r in recs {
        match gairmet(r) {
            Some(h) => out.items.push(h),
            None => out.skipped += 1,
        }
    }
    Ok(out)
}

fn gairmet(r: &Value) -> Option<Hazard> {
    let hz = string(r.get("hazard"))?.to_ascii_uppercase();
    if hz.contains("FZLVL") {
        return None; // freezing level contours are lines, not areas
    }
    let kind = hazard_kind(&hz);
    let severity = string(r.get("severity"))
        .and_then(|s| Severity::parse_intensity(&s))
        .unwrap_or(Severity::Moderate);
    let fzl = |k: &str| altitude_ft(r.get(k), 1000.0);
    let level = |k: &str, fzl_key: &str, default: i32| match string(r.get(k)).as_deref() {
        Some(s) if s.eq_ignore_ascii_case("FZL") => fzl(fzl_key).unwrap_or(default),
        _ => altitude_ft(r.get(k), 1000.0).unwrap_or(default),
    };
    let floor = level("base", "fzlbase", 0);
    // Products without a top: TURB-LO stops at FL180, and low-level wind
    // shear is "below 2000 ft AGL", which we have no terrain for, so allow up
    // to 8,000 ft MSL to cover high-elevation airports.
    let default_top = match hz.as_str() {
        "TURB-LO" => 18_000,
        "LLWS" => 8_000,
        _ => 45_000,
    };
    let mut ceiling = level("top", "fzltop", default_top);
    if ceiling <= floor {
        ceiling = floor.max(18_000) + 1_000;
    }
    let valid = time(r.get("validTime")).or_else(|| time(r.get("issueTime")))?;
    let area = Polygon::new(coords(r.get("coords"))?).ok()?;
    let product = string(r.get("product"))
        .unwrap_or_default()
        .to_ascii_uppercase();
    let fh = int(r.get("forecastHour")).unwrap_or(0);
    let tag = string(r.get("tag")).unwrap_or_default();
    let id = format!(
        "ga-{}",
        stable_id(&[
            &product,
            &tag,
            &hz,
            &fh.to_string(),
            &valid.to_string(),
            &format!("{:.2}", area.centroid().lat)
        ])
    );
    Some(Hazard {
        id,
        source: HazardSource::GAirmet,
        kind,
        severity,
        floor_ft: floor,
        ceiling_ft: ceiling,
        area,
        valid_from: valid - 90 * 60,
        valid_to: valid + 90 * 60,
        label: format!(
            "G-AIRMET {} {hz}",
            if product.is_empty() { "" } else { &product }
        )
        .replace("  ", " "),
        raw: None,
    })
}

/// `/api/data/pirep?format=json`: pilot reports (PIREPs and AIREPs).
pub fn parse_pireps(body: &[u8]) -> Result<Parsed<Pirep>, ParseError> {
    let v: Value = serde_json::from_slice(body)?;
    let recs = records(&v)?;
    let mut out = Parsed::with_capacity(recs.len());
    for r in recs {
        match pirep(r) {
            Some(p) => out.items.push(p),
            None => out.skipped += 1,
        }
    }
    Ok(out)
}

fn worst(r: &Value, keys: &[&str]) -> Option<Severity> {
    keys.iter()
        .filter_map(|k| string(r.get(*k)))
        .filter_map(|s| Severity::parse_intensity(&s))
        .max()
}

fn pirep(r: &Value) -> Option<Pirep> {
    let pos = LatLon::new(num(r.get("lat"))?, num(r.get("lon"))?);
    if !pos.is_valid() {
        return None;
    }
    let obs_time = time(r.get("obsTime")).or_else(|| time(r.get("receiptTime")))?;
    let raw = string(r.get("rawOb")).unwrap_or_default();
    let alt_ft = altitude_ft(r.get("fltLvl"), 1000.0).filter(|a| *a > 0);
    let kind = string(r.get("pirepType"))
        .unwrap_or_default()
        .to_ascii_uppercase();
    Some(Pirep {
        id: string(r.get("pirepId")).unwrap_or_else(|| {
            stable_id(&[
                &raw,
                &obs_time.to_string(),
                &format!("{:.3},{:.3}", pos.lat, pos.lon),
            ])
        }),
        pos,
        alt_ft,
        obs_time,
        aircraft_type: string(r.get("acType")),
        turbulence: worst(r, &["tbInt1", "tbInt2"]),
        icing: worst(r, &["icgInt1", "icgInt2"]),
        urgent: kind.contains("URGENT") || raw.contains(" UUA "),
        raw,
    })
}

/// `/api/data/metar?format=json`.
pub fn parse_metars(body: &[u8]) -> Result<Parsed<Metar>, ParseError> {
    let v: Value = serde_json::from_slice(body)?;
    let recs = records(&v)?;
    let mut out = Parsed::with_capacity(recs.len());
    for r in recs {
        match metar(r) {
            Some(m) => out.items.push(m),
            None => out.skipped += 1,
        }
    }
    Ok(out)
}

fn metar(r: &Value) -> Option<Metar> {
    let station = string(r.get("icaoId"))?;
    let pos = LatLon::new(num(r.get("lat"))?, num(r.get("lon"))?);
    let ceiling_ft = r
        .get("clouds")
        .and_then(Value::as_array)
        .and_then(|layers| {
            layers
                .iter()
                .filter(|l| {
                    matches!(
                        string(l.get("cover")).as_deref(),
                        Some("BKN" | "OVC" | "OVX" | "VV")
                    )
                })
                .filter_map(|l| int(l.get("base")).map(|b| b as i32))
                .min()
        });
    let visibility_sm = num(r.get("visib"));
    let flight_category = match string(r.get("fltCat")).as_deref() {
        Some("VFR") => Some(FlightCategory::Vfr),
        Some("MVFR") => Some(FlightCategory::Mvfr),
        Some("IFR") => Some(FlightCategory::Ifr),
        Some("LIFR") => Some(FlightCategory::Lifr),
        _ => derive_category(ceiling_ft, visibility_sm),
    };
    Some(Metar {
        name: string(r.get("name")),
        pos,
        obs_time: time(r.get("obsTime")).or_else(|| time(r.get("reportTime")))?,
        flight_category,
        wind_dir_deg: int(r.get("wdir")).map(|x| x as i32),
        wind_kt: int(r.get("wspd")).map(|x| x as i32),
        gust_kt: int(r.get("wgst")).map(|x| x as i32),
        visibility_sm,
        ceiling_ft,
        wx: string(r.get("wxString")),
        raw: string(r.get("rawOb")).unwrap_or_default(),
        station,
    })
}

/// FAA flight categories from ceiling (ft AGL) and visibility (statute miles).
pub fn derive_category(ceiling_ft: Option<i32>, vis_sm: Option<f64>) -> Option<FlightCategory> {
    if ceiling_ft.is_none() && vis_sm.is_none() {
        return None;
    }
    let c = ceiling_ft.unwrap_or(i32::MAX);
    let v = vis_sm.unwrap_or(f64::MAX);
    Some(if c < 500 || v < 1.0 {
        FlightCategory::Lifr
    } else if c < 1000 || v < 3.0 {
        FlightCategory::Ifr
    } else if c <= 3000 || v <= 5.0 {
        FlightCategory::Mvfr
    } else {
        FlightCategory::Vfr
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn airsigmet_records() {
        let body = r#"[
          {"icaoId":"KKCI","alphaChar":"N","seriesId":"3","airSigmetType":"SIGMET","hazard":"TURB",
           "validTimeFrom":1797364800,"validTimeTo":1797379200,"altitudeLow1":28000,"altitudeHi1":39000,
           "coords":[{"lat":40.1,"lon":-105.2},{"lat":41.0,"lon":-101.0},{"lat":38.5,"lon":-100.2},{"lat":37.9,"lon":-104.8}],
           "rawAirSigmet":"SIGMET NOVEMBER 3 VALID UNTIL 2240 ... SEV TURB BTN FL280 AND FL390"},
          {"icaoId":"KKCI","seriesId":"45C","airSigmetType":"SIGMET","hazard":"CONVECTIVE",
           "validTimeFrom":"2026-12-15T19:55:00Z","validTimeTo":"2026-12-15T21:55:00Z","altitudeHi1":"FL450",
           "coords":"35.0,-97.0;36.0,-95.0;34.0,-94.0"},
          {"airSigmetType":"AIRMET","hazard":"ICE","severity":"LGT-MOD","validTimeFrom":1797364800,
           "altitudeLow1":"FZL","altitudeHi1":220,
           "coords":[[45,-120],[46,-115],[43,-114]]},
          {"airSigmetType":"OUTLOOK","hazard":"CONVECTIVE","validTimeFrom":1797364800,"coords":[[1,1],[2,2],[1,2]]},
          {"airSigmetType":"SIGMET","hazard":"TURB","validTimeFrom":1797364800,"coords":[{"lat":1,"lon":1}]}
        ]"#;
        let p = parse_airsigmet(body.as_bytes()).unwrap();
        assert_eq!(p.items.len(), 3);
        assert_eq!(p.skipped, 2, "outlook and a 1-point area");

        let sev = &p.items[0];
        assert_eq!(sev.kind, HazardKind::Turbulence);
        assert_eq!(sev.source, HazardSource::Sigmet);
        assert_eq!(sev.severity, Severity::Severe);
        assert_eq!((sev.floor_ft, sev.ceiling_ft), (28_000, 39_000));
        assert_eq!(sev.label, "SIGMET N 3");
        assert!(sev.area.contains(LatLon::new(39.5, -103.0)));

        let conv = &p.items[1];
        assert_eq!(conv.source, HazardSource::ConvectiveSigmet);
        assert_eq!(conv.kind, HazardKind::Convective);
        assert_eq!(conv.ceiling_ft, 60_000);
        assert_eq!(conv.valid_to - conv.valid_from, 7200);
        assert_eq!(conv.label, "Convective SIGMET 45C");

        let ice = &p.items[2];
        assert_eq!(ice.source, HazardSource::Airmet);
        assert_eq!(ice.severity, Severity::Moderate, "LGT-MOD rounds up");
        assert_eq!(ice.ceiling_ft, 22_000);
        assert_eq!(
            ice.valid_to - ice.valid_from,
            7200,
            "missing end time defaults to 2 hours"
        );

        // Ids are stable across polls.
        let again = parse_airsigmet(body.as_bytes()).unwrap();
        assert_eq!(again.items[1].id, conv.id);
    }

    #[test]
    fn gairmet_records() {
        let body = r#"[
          {"receiptTime":"2026-12-15T20:45:00Z","issueTime":"2026-12-15T20:45:00Z","validTime":"2026-12-15T21:00:00Z",
           "product":"TANGO","tag":"2W","forecastHour":0,"hazard":"TURB-HI","base":"FL300","top":"FL410",
           "coords":[{"lat":"42.5","lon":"-110.0"},{"lat":"44.0","lon":"-104.0"},{"lat":"40.0","lon":"-103.5"}]},
          {"validTime":1797368400,"product":"ZULU","forecastHour":3,"hazard":"ICE","base":"FZL","fzlbase":"080","top":"180",
           "coords":[{"lat":47,"lon":-123},{"lat":48,"lon":-118},{"lat":45,"lon":-119}]},
          {"validTime":1797368400,"product":"ZULU","forecastHour":0,"hazard":"FZLVL","coords":[{"lat":1,"lon":1},{"lat":2,"lon":2},{"lat":3,"lon":1}]}
        ]"#;
        let p = parse_gairmet(body.as_bytes()).unwrap();
        assert_eq!(p.items.len(), 2);
        assert_eq!(p.skipped, 1);
        let t = &p.items[0];
        assert_eq!(t.kind, HazardKind::Turbulence);
        assert_eq!((t.floor_ft, t.ceiling_ft), (30_000, 41_000));
        assert_eq!(t.label, "G-AIRMET TANGO TURB-HI");
        assert_eq!(t.valid_to - t.valid_from, 3 * 3600);
        let ice = &p.items[1];
        assert_eq!((ice.floor_ft, ice.ceiling_ft), (8_000, 18_000));
    }

    #[test]
    fn pirep_records() {
        let body = r#"[
          {"receiptTime":"2026-12-15 20:31:00","obsTime":1797366600,"acType":"B738","lat":39.6,"lon":-104.2,
           "fltLvl":350,"fltLvlType":"CRUISE","tbInt1":"MOD","tbType1":"CHOP","tbInt2":"MOD-SEV",
           "icgInt1":"NEG","pirepType":"PIREP","rawOb":"DEN UA /OV DEN090030/TM 2030/FL350/TP B738/TB MOD-SEV"},
          {"obsTime":1797366600,"lat":41.0,"lon":-90.0,"fltLvl":"DURD","icgInt1":"LGT","pirepType":"Urgent PIREP",
           "rawOb":"MLI UUA /OV MLI/TM 2030/FLDURD/TP CRJ9/IC LGT RIME"},
          {"obsTime":1797366600,"lon":-90.0}
        ]"#;
        let p = parse_pireps(body.as_bytes()).unwrap();
        assert_eq!(p.items.len(), 2);
        assert_eq!(p.skipped, 1);
        assert_eq!(p.items[0].turbulence, Some(Severity::Severe));
        assert_eq!(p.items[0].icing, None);
        assert_eq!(p.items[0].alt_ft, Some(35_000));
        assert!(p.items[1].urgent);
        assert_eq!(
            p.items[1].alt_ft, None,
            "during descent has no single altitude"
        );
    }

    #[test]
    fn metar_records() {
        let body = r#"[
          {"icaoId":"KDEN","obsTime":1797366600,"name":"Denver Intl, CO, US","lat":39.847,"lon":-104.656,
           "wdir":"VRB","wspd":4,"visib":"10+","fltCat":"VFR","clouds":[{"cover":"FEW","base":9000}],
           "rawOb":"METAR KDEN 152053Z VRB04KT 10SM FEW090 M02/M12 A3012"},
          {"icaoId":"KSEA","obsTime":1797366600,"lat":47.44,"lon":-122.31,"wdir":180,"wspd":14,"wgst":24,"visib":2,
           "clouds":[{"cover":"BKN","base":800},{"cover":"OVC","base":1500}],"wxString":"-RA BR","rawOb":"METAR KSEA ..."}
        ]"#;
        let p = parse_metars(body.as_bytes()).unwrap();
        assert_eq!(p.items.len(), 2);
        let den = &p.items[0];
        assert_eq!(den.wind_dir_deg, None);
        assert_eq!(den.visibility_sm, Some(10.0));
        assert_eq!(den.flight_category, Some(FlightCategory::Vfr));
        let sea = &p.items[1];
        assert_eq!(sea.ceiling_ft, Some(800));
        assert_eq!(
            sea.flight_category,
            Some(FlightCategory::Ifr),
            "derived when the feed omits it"
        );
    }

    #[test]
    fn wrong_shapes_are_errors_not_panics() {
        assert!(parse_airsigmet(b"{\"error\":\"bad\"}").is_err());
        assert!(parse_metars(b"").is_err());
        assert_eq!(parse_pireps(b"[]").unwrap().items.len(), 0);
    }
}
