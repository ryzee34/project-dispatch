//! Wiring: frames in, engine cycles out.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use crate::frame::{Arrived, Recorder};
use crate::store::Store;

/// Applies frames to the store in arrival order, writing each to the
/// recorder first when recording.
pub async fn apply_loop(
    mut rx: mpsc::Receiver<Arrived>,
    store: Arc<Store>,
    mut recorder: Option<Recorder>,
    stop: CancellationToken,
) -> Option<Recorder> {
    loop {
        let arrived = tokio::select! {
            _ = stop.cancelled() => break,
            a = rx.recv() => match a { Some(a) => a, None => break },
        };
        if let Some(rec) = recorder.as_mut()
            && let Err(e) = rec.write(&arrived.frame)
        {
            tracing::error!(error = %e, "recording failed; continuing without it");
            recorder = None;
        }
        metrics::gauge!("dispatch_ingest_queue_depth").set(rx.len() as f64);
        store.apply(arrived);
    }
    recorder
}

/// Runs an incremental engine pass when new data arrives (after a short
/// debounce, so a burst of frames costs one pass) and a full pass on a fixed
/// tick, so alert ETAs keep counting down between data.
pub async fn engine_loop(
    store: Arc<Store>,
    tick: Duration,
    debounce: Duration,
    stop: CancellationToken,
) {
    let mut iv = tokio::time::interval(tick);
    iv.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let full = tokio::select! {
            _ = stop.cancelled() => return,
            _ = store.notify.notified() => {
                tokio::time::sleep(debounce).await;
                false
            }
            _ = iv.tick() => true,
        };
        store.cycle(full).await;
    }
}
