//! `dispatchd export`: bakes a recording into a static timeline the web
//! console can play when the live server is asleep (free hosting spins down
//! when idle). It runs the same engine and alert book as the server, offline.

use std::collections::HashMap;
use std::path::Path;

use dispatch_core::alerts::AlertBook;
use dispatch_core::engine::{EngineConfig, HazardIndex, evaluate};
use dispatch_core::{Aircraft, Hazard, Pirep};
use serde::Serialize;
use serde_json::json;

use crate::frame::{Frame, read_recording};

#[derive(Serialize)]
struct Keyframe {
    t: i64,
    /// Same compact rows as the live `traffic` message.
    flights: Vec<serde_json::Value>,
    /// Indexes into the document's `alerts` table: most alerts are identical
    /// from one keyframe to the next, so each distinct one is stored once.
    alerts: Vec<usize>,
    /// Index into `weather`.
    weather: usize,
}

pub fn run(recording: &Path, out: &Path, every_s: i64, max_frames: usize) -> anyhow::Result<()> {
    let frames = read_recording(recording)?;
    anyhow::ensure!(!frames.is_empty(), "recording is empty");
    let cfg = EngineConfig::default();
    let t0 = frames[0].t();
    let t_end = frames.last().map(Frame::t).unwrap_or(t0);

    let mut traffic: HashMap<String, Aircraft> = HashMap::new();
    let mut feeds: HashMap<String, Vec<Hazard>> = HashMap::new();
    let mut pireps: Vec<Pirep> = Vec::new();
    let mut book = AlertBook::default();
    let mut weather: Vec<serde_json::Value> = Vec::new();
    let mut weather_dirty = true;
    let mut idx = HazardIndex::default();
    let mut keyframes = Vec::new();
    let mut alert_table: Vec<serde_json::Value> = Vec::new();
    let mut alert_ids: HashMap<String, usize> = HashMap::new();
    let mut fi = 0;
    let mut t = t0 + every_s.min(60);

    while t <= t_end + 60 && keyframes.len() < max_frames {
        while fi < frames.len() && frames[fi].t() <= t {
            match &frames[fi] {
                Frame::Traffic { aircraft, .. } => {
                    for a in aircraft {
                        if traffic.get(&a.hex).is_none_or(|c| c.seen_at <= a.seen_at) {
                            traffic.insert(a.hex.clone(), a.clone());
                        }
                    }
                }
                Frame::Hazards { feed, hazards, .. } => {
                    feeds.insert(feed.clone(), hazards.clone());
                    weather_dirty = true;
                }
                Frame::Pireps { pireps: p, .. } => {
                    pireps = p.clone();
                    weather_dirty = true;
                }
                Frame::Metars { .. } => {}
            }
            fi += 1;
        }
        if weather_dirty {
            let hz: Vec<Hazard> = feeds
                .values()
                .flatten()
                .filter(|h| h.valid_to >= t)
                .cloned()
                .collect();
            let pr: Vec<Pirep> = pireps
                .iter()
                .filter(|p| t - p.obs_time <= cfg.pirep_max_age_s)
                .cloned()
                .collect();
            idx = HazardIndex::build(hz, pr);
            let visible = crate::store::visible_hazards(&idx, t);
            weather.push(json!({ "t": t, "hazards": visible, "pireps": idx.pireps() }));
            weather_dirty = false;
        }
        traffic.retain(|_, a| t - a.seen_at <= cfg.max_position_age_s);
        let mut flights: Vec<Aircraft> = traffic.values().cloned().collect();
        flights.sort_by(|a, b| a.hex.cmp(&b.hex));
        book.reconcile(&evaluate(&flights, &idx, t, &cfg), t);
        keyframes.push(Keyframe {
            t,
            flights: flights
                .iter()
                .filter(|a| !a.on_ground)
                .map(|a| {
                    json!([
                        a.hex,
                        a.callsign,
                        (a.pos.lat * 1e3).round() / 1e3,
                        (a.pos.lon * 1e3).round() / 1e3,
                        a.alt_ft,
                        a.gs_kt.map(|v| v.round()),
                        a.track_deg.map(|v| v.round()),
                        a.type_code,
                        a.vrate_fpm.map(|v| v.round())
                    ])
                })
                .collect(),
            alerts: book
                .sorted()
                .iter()
                .map(|a| {
                    let mut v = serde_json::to_value(a).unwrap_or_default();
                    for k in ["lat", "lon"] {
                        if let Some(x) = v["entry"][k].as_f64() {
                            v["entry"][k] = json!((x * 1e3).round() / 1e3);
                        }
                    }
                    let key = v.to_string();
                    *alert_ids.entry(key).or_insert_with(|| {
                        alert_table.push(v);
                        alert_table.len() - 1
                    })
                })
                .collect(),
            weather: weather.len() - 1,
        });
        t += every_s;
    }

    let doc = json!({
        "source": recording.file_name().map(|f| f.to_string_lossy().to_string()),
        "start": t0,
        "end": t_end,
        "every_s": every_s,
        "horizon_min": cfg.horizon_min,
        "weather": weather,
        "alerts": alert_table,
        "frames": keyframes,
    });
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(out, serde_json::to_vec(&doc)?)?;
    let size = std::fs::metadata(out)?.len();
    println!(
        "wrote {} keyframes, {} weather sets, {:.1} MB to {}",
        keyframes_len(&doc),
        weather_len(&doc),
        size as f64 / 1e6,
        out.display()
    );
    Ok(())
}

fn keyframes_len(doc: &serde_json::Value) -> usize {
    doc["frames"].as_array().map_or(0, Vec::len)
}

fn weather_len(doc: &serde_json::Value) -> usize {
    doc["weather"].as_array().map_or(0, Vec::len)
}
