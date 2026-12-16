//! WebSocket fan-out with explicit backpressure.
//!
//! Each client reads from a bounded broadcast channel. A client that falls
//! more than the channel's capacity behind gets `Lagged` instead of making
//! the server buffer for it; we answer with a fresh snapshot ("resync") so
//! its picture is correct again. A client whose socket stops draining (a
//! send takes longer than `SEND_TIMEOUT`) is disconnected rather than allowed
//! to hold memory. Neither case slows anyone else down.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures::{SinkExt, StreamExt};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;

use crate::api::AppState;
use crate::ops;

pub const SEND_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn upgrade(ws: WebSocketUpgrade, State(state): State<AppState>) -> Response {
    if state.app.store.client_count() >= state.max_ws_clients {
        metrics::counter!("dispatch_ws_rejected_total").increment(1);
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "too many live clients; try again shortly",
        )
            .into_response();
    }
    ws.max_message_size(16 * 1024)
        .on_upgrade(move |socket| client(socket, state))
}

type Sink = futures::stream::SplitSink<WebSocket, Message>;

async fn send(
    sink: &mut Sink,
    text: Arc<str>,
) -> Result<Result<(), axum::Error>, tokio::time::error::Elapsed> {
    tokio::time::timeout(
        SEND_TIMEOUT,
        sink.send(Message::Text(Utf8Bytes::from(&*text))),
    )
    .await
}

fn snapshot(state: &AppState) -> Vec<Arc<str>> {
    let store = &state.app.store;
    let now = store.clock.now();
    let view = store.view();
    let alerts: Vec<ops::AlertView> = view
        .alerts
        .iter()
        .map(|a| ops::alert_view(a, now))
        .collect();
    let alerts_full =
        json!({ "type": "alerts", "t": now, "alerts": &*view.alerts, "views": alerts }).to_string();
    vec![
        store.weather_message(),
        store.traffic_message(),
        Arc::from(alerts_full),
        store.health_message(),
    ]
}

async fn client(socket: WebSocket, state: AppState) {
    let store = state.app.store.clone();
    // Subscribe before taking the snapshot so nothing published in between is lost.
    let mut rx = store.subscribe();
    let (mut sink, mut stream) = socket.split();
    metrics::gauge!("dispatch_ws_clients").increment(1.0);

    let hello = json!({
        "type": "hello",
        "t": store.clock.now(),
        "mode": store.mode,
        "version": env!("CARGO_PKG_VERSION"),
        "horizon_min": store.cfg.horizon_min,
        "read_only": state.app.read_only,
    })
    .to_string();
    let mut initial = vec![Arc::from(hello)];
    initial.extend(snapshot(&state));

    let mut ok = true;
    for m in initial {
        if !matches!(send(&mut sink, m).await, Ok(Ok(()))) {
            ok = false;
            break;
        }
    }

    while ok {
        tokio::select! {
            msg = rx.recv() => {
                let out = match msg {
                    Ok(m) => vec![m],
                    Err(RecvError::Lagged(n)) => {
                        metrics::counter!("dispatch_ws_lagged_total").increment(1);
                        tracing::debug!(skipped = n, "client lagged; sending a fresh snapshot");
                        let mut v = vec![Arc::from(json!({ "type": "resync", "skipped": n }).to_string())];
                        v.extend(snapshot(&state));
                        v
                    }
                    Err(RecvError::Closed) => break,
                };
                for m in out {
                    match send(&mut sink, m).await {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => { ok = false; break; }
                        Err(_) => {
                            metrics::counter!("dispatch_ws_slow_disconnects_total").increment(1);
                            tracing::info!("disconnecting a client that stopped reading");
                            ok = false;
                            break;
                        }
                    }
                }
            }
            incoming = stream.next() => match incoming {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                // Clients don't send commands over the socket; acks go through REST.
                Some(Ok(_)) => {}
            },
            _ = state.stop.cancelled() => {
                let _ = sink.send(Message::Close(None)).await;
                break;
            }
        }
    }
    metrics::gauge!("dispatch_ws_clients").decrement(1.0);
}
