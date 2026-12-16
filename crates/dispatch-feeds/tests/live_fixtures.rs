//! Parsers against real responses, captured by the "Record live data"
//! workflow (`dispatchd record --raw-dir fixtures/raw`) on 2026-12-16.

use dispatch_core::{FlightCategory, HazardKind, HazardSource, LatLon, Severity};
use dispatch_feeds::{adsb, awc};

fn raw(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/../../fixtures/raw/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

#[test]
fn sigmets() {
    let p = awc::parse_airsigmet(&raw("awc.airsigmet")).unwrap();
    assert_eq!((p.items.len(), p.skipped), (5, 0));

    // SIGMET ROMEO 8: OCNL SEV TURB BTN FL200 AND FL350 over the northeast.
    let romeo = p
        .items
        .iter()
        .find(|h| h.label.contains("ROMEO 8"))
        .unwrap();
    assert_eq!(romeo.source, HazardSource::Sigmet);
    assert_eq!(
        (romeo.kind, romeo.severity),
        (HazardKind::Turbulence, Severity::Severe)
    );
    assert_eq!((romeo.floor_ft, romeo.ceiling_ft), (20_000, 35_000));
    assert!(
        romeo.area.contains(LatLon::new(41.0, -74.0)),
        "New York area"
    );
    assert!(!romeo.area.contains(LatLon::new(39.0, -104.0)));

    // XRAY 6 gives only a top: surface to 18,000 ft.
    let xray = p.items.iter().find(|h| h.label.contains("XRAY 6")).unwrap();
    assert_eq!((xray.floor_ft, xray.ceiling_ft), (0, 18_000));

    // Convective SIGMETs report storm tops (FL350 here); the hazard keeps a
    // 5,000 ft buffer above them.
    let conv: Vec<_> = p
        .items
        .iter()
        .filter(|h| h.source == HazardSource::ConvectiveSigmet)
        .collect();
    assert_eq!(conv.len(), 2);
    assert!(conv.iter().any(|h| h.ceiling_ft == 40_000));
    assert!(
        conv.iter()
            .all(|h| h.kind == HazardKind::Convective && h.valid_to - h.valid_from == 3600)
    );
}

#[test]
fn gairmets() {
    let p = awc::parse_gairmet(&raw("awc.gairmet")).unwrap();
    // 16 freezing-level contours (FZLVL and M_FZLVL) are skipped as non-areas.
    assert_eq!((p.items.len(), p.skipped), (25, 16));
    assert!(
        p.items
            .iter()
            .all(|h| h.source == HazardSource::GAirmet && h.valid_to - h.valid_from == 3 * 3600)
    );

    let turb_hi: Vec<_> = p
        .items
        .iter()
        .filter(|h| h.label.ends_with("TURB-HI"))
        .collect();
    assert_eq!(turb_hi.len(), 4);
    assert!(
        turb_hi
            .iter()
            .any(|h| (h.floor_ft, h.ceiling_ft) == (34_000, 40_000))
    );
    assert!(turb_hi.iter().all(|h| h.severity == Severity::Moderate));

    // Icing from the freezing level: the base is the lowest freezing level (SFC).
    let ice: Vec<_> = p
        .items
        .iter()
        .filter(|h| h.kind == HazardKind::Icing)
        .collect();
    assert_eq!(ice.len(), 4);
    assert!(
        ice.iter()
            .any(|h| (h.floor_ft, h.ceiling_ft) == (0, 17_000))
    );

    let llws: Vec<_> = p
        .items
        .iter()
        .filter(|h| h.kind == HazardKind::WindShear)
        .collect();
    assert_eq!(llws.len(), 2);
    assert!(
        llws.iter().all(|h| h.ceiling_ft == 8_000),
        "LLWS is a low-level hazard"
    );

    let enroute = p.items.iter().filter(|h| h.kind.affects_enroute()).count();
    assert_eq!(
        enroute, 12,
        "turbulence, icing and LLWS; IFR, mountain obscuration and surface wind are not enroute"
    );
}

#[test]
fn pireps() {
    let p = awc::parse_pireps(&raw("awc.pirep")).unwrap();
    assert_eq!((p.items.len(), p.skipped), (58, 0));

    // "TB CONS LGT OCNL MOD" is moderate.
    let pub_ = p
        .items
        .iter()
        .find(|r| r.raw.contains("PUB245028"))
        .unwrap();
    assert_eq!(
        (pub_.alt_ft, pub_.turbulence),
        (Some(36_000), Some(Severity::Moderate))
    );
    // "IC LGT-MOD MIX": ranges round up.
    let bjj = p
        .items
        .iter()
        .find(|r| r.raw.contains("BSV360010"))
        .unwrap();
    assert_eq!(
        (bjj.alt_ft, bjj.icing),
        (Some(11_500), Some(Severity::Moderate))
    );
    // "TB NEG" is no turbulence.
    let dsm = p
        .items
        .iter()
        .find(|r| r.raw.contains("DSM130035"))
        .unwrap();
    assert_eq!(dsm.turbulence, None);
}

#[test]
fn metars() {
    let p = awc::parse_metars(&raw("awc.metar")).unwrap();
    assert_eq!((p.items.len(), p.skipped), (38, 0));
    let bos = p.items.iter().find(|m| m.station == "KBOS").unwrap();
    assert_eq!(bos.flight_category, Some(FlightCategory::Ifr));
    assert_eq!((bos.ceiling_ft, bos.visibility_sm), (Some(800), Some(3.0)));
    let atl = p.items.iter().find(|m| m.station == "KATL").unwrap();
    assert_eq!(
        (atl.flight_category, atl.ceiling_ft),
        (Some(FlightCategory::Vfr), None)
    );
}

#[test]
fn adsb_lol() {
    let body = raw("adsb-adsb.lol");
    let p = adsb::parse_readsb(&body, "adsb.lol", 0).unwrap();
    assert!(p.items.len() > 20, "{} aircraft", p.items.len());
    assert!(
        p.items
            .iter()
            .all(|a| a.hex.len() == 6 && a.seen_at > 1_797_000_000)
    );
    let airborne = p
        .items
        .iter()
        .filter(|a| !a.on_ground && a.alt_ft.is_some())
        .count();
    assert!(airborne * 2 > p.items.len(), "mostly airborne");
}
