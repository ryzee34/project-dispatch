//! ADS-B position parsers.
//!
//! adsb.lol and airplanes.live both serve readsb's v2 JSON (`{"ac": [...],
//! "now": <ms>}`); OpenSky serves positional arrays in SI units. Both map
//! into [`Aircraft`].

use dispatch_core::{Aircraft, LatLon};
use serde_json::Value;

use crate::lenient::{int, num, string};
use crate::{ParseError, Parsed};

/// Positions older than this (seconds) are dropped at the parser.
pub const MAX_POSITION_AGE_S: f64 = 60.0;

const M_TO_FT: f64 = 3.280_84;
const MS_TO_KT: f64 = 1.943_84;
const MS_TO_FPM: f64 = 196.850_4;

/// Parses a readsb v2 response (adsb.lol, airplanes.live). `fetched_at` is
/// used when the payload has no `now`.
pub fn parse_readsb(
    body: &[u8],
    source: &str,
    fetched_at: i64,
) -> Result<Parsed<Aircraft>, ParseError> {
    let v: Value = serde_json::from_slice(body)?;
    let now = crate::lenient::time(v.get("now")).unwrap_or(fetched_at);
    let list = v
        .get("ac")
        .or_else(|| v.get("aircraft"))
        .and_then(Value::as_array)
        .ok_or(ParseError::Shape("no `ac` array"))?;
    let mut out = Parsed::with_capacity(list.len());
    for a in list {
        match readsb_aircraft(a, source, now) {
            Some(ac) => out.items.push(ac),
            None => out.skipped += 1,
        }
    }
    Ok(out)
}

fn readsb_aircraft(a: &Value, source: &str, now: i64) -> Option<Aircraft> {
    let hex = string(a.get("hex"))?
        .trim_start_matches('~')
        .to_ascii_lowercase();
    let seen_pos = num(a.get("seen_pos")).unwrap_or(0.0);
    if seen_pos > MAX_POSITION_AGE_S {
        return None;
    }
    let pos = LatLon::new(num(a.get("lat"))?, num(a.get("lon"))?);
    if !pos.is_valid() {
        return None;
    }
    let (alt_ft, on_ground) = match a.get("alt_baro") {
        Some(Value::String(s)) if s.eq_ignore_ascii_case("ground") => (Some(0), true),
        other => (num(other).map(|f| f as i32), false),
    };
    Some(Aircraft {
        hex,
        callsign: string(a.get("flight")),
        registration: string(a.get("r")),
        type_code: string(a.get("t")),
        pos,
        alt_ft: alt_ft.or_else(|| int(a.get("alt_geom")).map(|x| x as i32)),
        on_ground,
        gs_kt: num(a.get("gs")),
        track_deg: num(a.get("track")).or_else(|| num(a.get("true_heading"))),
        vrate_fpm: num(a.get("baro_rate")).or_else(|| num(a.get("geom_rate"))),
        selected_alt_ft: int(a.get("nav_altitude_mcp"))
            .or_else(|| int(a.get("nav_altitude_fms")))
            .map(|x| x as i32),
        squawk: string(a.get("squawk")),
        seen_at: now - seen_pos.round() as i64,
        source: source.to_string(),
    })
}

/// Parses OpenSky's `/api/states/all` response.
///
/// Each state is an array: [icao24, callsign, origin_country, time_position,
/// last_contact, longitude, latitude, baro_altitude (m), on_ground,
/// velocity (m/s), true_track, vertical_rate (m/s), sensors, geo_altitude,
/// squawk, spi, position_source, category].
pub fn parse_opensky(body: &[u8], fetched_at: i64) -> Result<Parsed<Aircraft>, ParseError> {
    let v: Value = serde_json::from_slice(body)?;
    let now = crate::lenient::time(v.get("time")).unwrap_or(fetched_at);
    let states = match v.get("states") {
        Some(Value::Array(s)) => s.as_slice(),
        Some(Value::Null) => &[], // OpenSky sends null for an empty box
        _ => return Err(ParseError::Shape("no `states` array")),
    };
    let mut out = Parsed::with_capacity(states.len());
    for s in states {
        match opensky_state(s, now) {
            Some(ac) => out.items.push(ac),
            None => out.skipped += 1,
        }
    }
    Ok(out)
}

fn opensky_state(s: &Value, now: i64) -> Option<Aircraft> {
    let f = s.as_array()?;
    let at = |i: usize| f.get(i);
    let time_position = int(at(3))?;
    if (now - time_position) as f64 > MAX_POSITION_AGE_S {
        return None;
    }
    let pos = LatLon::new(num(at(6))?, num(at(5))?);
    if !pos.is_valid() {
        return None;
    }
    let on_ground = at(8).and_then(Value::as_bool).unwrap_or(false);
    let baro_m = num(at(7)).or_else(|| num(at(13)));
    Some(Aircraft {
        hex: string(at(0))?.to_ascii_lowercase(),
        callsign: string(at(1)),
        registration: None,
        type_code: None,
        pos,
        alt_ft: if on_ground {
            Some(0)
        } else {
            baro_m.map(|m| (m * M_TO_FT).round() as i32)
        },
        on_ground,
        gs_kt: num(at(9)).map(|v| v * MS_TO_KT),
        track_deg: num(at(10)),
        vrate_fpm: num(at(11)).map(|v| v * MS_TO_FPM),
        selected_alt_ft: None,
        squawk: string(at(14)),
        seen_at: time_position,
        source: "opensky".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const READSB: &str = r#"{
      "ac": [
        {"hex":"a4b1c2","type":"adsb_icao","flight":"UAL1542 ","r":"N37502","t":"B39M",
         "alt_baro":36000,"alt_geom":36850,"gs":471.3,"track":84.2,"baro_rate":-64,
         "squawk":"3341","nav_altitude_mcp":36000,"lat":39.912,"lon":-103.551,
         "seen_pos":0.4,"seen":0.1,"messages":5123,"mlat":[],"tisb":[],"rssi":-21.4},
        {"hex":"ac9f00","flight":"SWA2210","alt_baro":"ground","gs":12.0,"track":270,
         "lat":39.85,"lon":-104.67,"seen_pos":1.0,"seen":1.0,"messages":10,"mlat":[],"tisb":[],"rssi":-30},
        {"hex":"~2d0f11","flight":"","alt_baro":4500,"lat":40.1,"lon":-104.9,"seen_pos":2.0,
         "seen":2.0,"messages":3,"mlat":[],"tisb":["lat"],"rssi":-35},
        {"hex":"abcdef","alt_baro":12000,"seen":0.2,"messages":1,"mlat":[],"tisb":[],"rssi":-30},
        {"hex":"bbbbbb","alt_baro":12000,"lat":40.0,"lon":-104.0,"seen_pos":300,"seen":0.2,
         "messages":1,"mlat":[],"tisb":[],"rssi":-30}
      ],
      "msg":"No error","now":1797367125000,"total":5,"ctime":1797367125000,"ptime":12
    }"#;

    #[test]
    fn readsb_v2() {
        let p = parse_readsb(READSB.as_bytes(), "adsb.lol", 0).unwrap();
        assert_eq!(p.items.len(), 3);
        assert_eq!(p.skipped, 2, "no position, and a five minute old position");
        let ual = &p.items[0];
        assert_eq!(ual.callsign.as_deref(), Some("UAL1542"));
        assert_eq!(ual.alt_ft, Some(36_000));
        assert_eq!(ual.selected_alt_ft, Some(36_000));
        assert_eq!(ual.vrate_fpm, Some(-64.0));
        assert_eq!(ual.seen_at, 1_797_367_125);
        assert!(p.items[1].on_ground);
        assert_eq!(p.items[2].hex, "2d0f11");
        assert_eq!(p.items[2].callsign, None, "blank callsigns are None");
    }

    #[test]
    fn readsb_rejects_wrong_shape() {
        assert!(matches!(
            parse_readsb(b"{\"msg\":\"rate limited\"}", "x", 0),
            Err(ParseError::Shape(_))
        ));
        assert!(matches!(
            parse_readsb(b"<html>", "x", 0),
            Err(ParseError::Json(_))
        ));
    }

    #[test]
    fn opensky_states() {
        let body = r#"{"time":1797367125,"states":[
          ["a4b1c2","UAL1542 ","United States",1797367120,1797367124,-103.551,39.912,10972.8,false,242.5,84.2,-0.33,null,11232.0,"3341",false,0,0],
          ["a00001",null,"United States",1797360000,1797367124,-103.0,39.0,1000.0,false,100.0,10.0,0.0,null,null,null,false,0,0],
          ["a00002","N1",  "United States",1797367120,1797367124,null,null,1000.0,false,100.0,10.0,0.0,null,null,null,false,0,0]
        ]}"#;
        let p = parse_opensky(body.as_bytes(), 0).unwrap();
        assert_eq!(p.items.len(), 1);
        assert_eq!(p.skipped, 2);
        let a = &p.items[0];
        assert_eq!(a.alt_ft, Some(36_000));
        assert!((a.gs_kt.unwrap() - 471.4).abs() < 0.1);
        assert!((a.vrate_fpm.unwrap() + 65.0).abs() < 1.0);
        let empty = parse_opensky(br#"{"time":1,"states":null}"#, 0).unwrap();
        assert!(empty.items.is_empty());
    }
}
