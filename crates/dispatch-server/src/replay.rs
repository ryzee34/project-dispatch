//! Replays a recording through the live pipeline on a virtual clock.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::frame::{Arrived, Frame};
use crate::store::{Store, Success};

pub async fn run(
    frames: Vec<Frame>,
    store: Arc<Store>,
    tx: mpsc::Sender<Arrived>,
    speed: f64,
    looped: bool,
    stop: CancellationToken,
) {
    let Some(first) = frames.first() else { return };
    let t0 = first.t();
    let t_end = frames.last().map(Frame::t).unwrap_or(t0);
    let speed = speed.max(0.01);
    for (name, every) in [
        ("adsb", 30),
        ("awc.airsigmet", 300),
        ("awc.gairmet", 900),
        ("awc.pirep", 300),
        ("awc.metar", 600),
    ] {
        store.health.register(name, every);
    }

    loop {
        store.reset();
        store.clock.set(t0);
        let start = Instant::now();
        // Keep the virtual clock moving between frames, so ETAs and ages tick.
        let ticker = {
            let store = store.clone();
            let stop = stop.clone();
            tokio::spawn(async move {
                let mut iv = tokio::time::interval(Duration::from_millis(250));
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => return,
                        _ = iv.tick() => {
                            let t = t0 + (start.elapsed().as_secs_f64() * speed) as i64;
                            store.clock.set(t.min(t_end + 60));
                        }
                    }
                }
            })
        };

        for f in &frames {
            let due = Duration::from_secs_f64((f.t() - t0) as f64 / speed);
            tokio::select! {
                _ = stop.cancelled() => { ticker.abort(); return; }
                _ = tokio::time::sleep_until((start + due).into()) => {}
            }
            store.clock.set(f.t());
            let name = match f {
                Frame::Traffic { .. } => "adsb",
                Frame::Hazards { feed, .. } if feed == "gairmet" => "awc.gairmet",
                Frame::Hazards { .. } => "awc.airsigmet",
                Frame::Pireps { .. } => "awc.pirep",
                Frame::Metars { .. } => "awc.metar",
            };
            let (n, provider, fallback) = match f {
                Frame::Traffic {
                    aircraft,
                    provider,
                    fallback,
                    ..
                } => (aircraft.len(), provider.as_str(), *fallback),
                Frame::Hazards { hazards, .. } => (hazards.len(), "recording", false),
                Frame::Pireps { pireps, .. } => (pireps.len(), "recording", false),
                Frame::Metars { metars, .. } => (metars.len(), "recording", false),
            };
            store.health.success(
                name,
                f.t(),
                Success {
                    records: n,
                    skipped: 0,
                    latency_ms: 0,
                    provider,
                    fallback,
                },
            );
            if tx.send(Arrived::now(f.clone())).await.is_err() {
                ticker.abort();
                return;
            }
        }
        // Let the last minute play out before looping.
        tokio::select! {
            _ = stop.cancelled() => { ticker.abort(); return; }
            _ = tokio::time::sleep(Duration::from_secs_f64(60.0 / speed)) => {}
        }
        ticker.abort();
        if !looped {
            return;
        }
        tracing::info!("replay finished; starting over");
    }
}
