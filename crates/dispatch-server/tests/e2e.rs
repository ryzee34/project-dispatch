//! End to end: frames in, then the same picture out over REST, WebSocket and MCP.

use std::sync::Arc;
use std::time::Duration;

use dispatch_core::engine::EngineConfig;
use dispatch_server::api::{AppState, router};
use dispatch_server::frame::Arrived;
use dispatch_server::ops::App;
use dispatch_server::store::{Clock, Mode, Store};
use dispatch_server::{mcp, synth};
use futures::StreamExt;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ClientConfig};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

async fn start() -> (String, Arc<Store>, CancellationToken) {
    start_with(false).await
}

async fn start_with(read_only: bool) -> (String, Arc<Store>, CancellationToken) {
    let t0 = Clock::System.now();
    let store = Store::new(Clock::System, Mode::Live, EngineConfig::default(), 64);
    for f in synth::frames(t0, 0, 30) {
        store.apply(Arrived::now(f));
    }
    store.cycle(true).await;
    let stop = CancellationToken::new();
    let app = App::new(store.clone(), None).read_only(read_only);
    let state = AppState {
        app: app.clone(),
        max_ws_clients: 4,
        stop: stop.clone(),
        metrics: None,
    };
    let r = router(state, &[], Some(mcp::router(app, &[], stop.clone())));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let s = stop.clone();
    tokio::spawn(async move {
        axum::serve(listener, r)
            .with_graceful_shutdown(async move { s.cancelled().await })
            .await
    });
    (format!("127.0.0.1:{}", addr.port()), store, stop)
}

async fn get(url: String) -> (u16, Value) {
    let r = reqwest::get(url).await.unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn rest_reports_the_synthetic_picture() {
    let (addr, _store, stop) = start().await;
    let (s, ov) = get(format!("http://{addr}/api/overview")).await;
    assert_eq!(s, 200);
    assert!(ov["flights_tracked"].as_u64().unwrap() > 100);
    assert!(
        ov["warnings"].as_u64().unwrap() >= 1,
        "the 7700 squawk at least"
    );

    let (s, alerts) = get(format!("http://{addr}/api/alerts?level=warning")).await;
    assert_eq!(s, 200);
    let first = &alerts["alerts"][0];
    assert_eq!(first["level"], "warning");

    let flight = first["flight"].as_str().unwrap();
    let (s, brief) = get(format!(
        "http://{addr}/api/flights/{}",
        flight.to_lowercase()
    ))
    .await;
    assert_eq!(s, 200, "callsign lookup ignores case");
    assert_eq!(brief["projected"].as_array().unwrap().len(), 7);

    let (s, route) = get(format!("http://{addr}/api/route?from=KDEN&to=KORD&fl=360")).await;
    assert_eq!(s, 200);
    assert!(
        route["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["name"] == "filed")
    );

    assert_eq!(get(format!("http://{addr}/api/flights/NOPE1")).await.0, 404);
    assert_eq!(
        get(format!("http://{addr}/api/route?from=KDEN&to=ZZZZ"))
            .await
            .0,
        400
    );
    assert_eq!(
        get(format!("http://{addr}/api/alerts?level=loud")).await.0,
        400
    );
    stop.cancel();
}

#[tokio::test]
async fn websocket_snapshot_then_live_updates() {
    let (addr, store, stop) = start().await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    let mut types = Vec::new();
    for _ in 0..5 {
        let Some(Ok(Message::Text(t))) = ws.next().await else {
            panic!("socket closed early")
        };
        let v: Value = serde_json::from_str(&t).unwrap();
        types.push(v["type"].as_str().unwrap().to_string());
    }
    assert_eq!(types, ["hello", "weather", "traffic", "alerts", "health"]);

    // An ack over REST shows up on the socket.
    let alert_id = store.view().alerts[0].alert.id.clone();
    let r = reqwest::Client::new()
        .post(format!("http://{addr}/api/alerts/{alert_id}/ack"))
        .json(&json!({ "by": "test", "note": "crew advised" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let got = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(Ok(Message::Text(t))) = ws.next().await {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["type"] == "alert" && v["event"]["event"] == "acknowledged" {
                return v;
            }
        }
        panic!("socket closed")
    })
    .await
    .expect("ack event within 2 s");
    assert_eq!(got["event"]["alert"]["ack"]["by"], "test");

    // A frame moving one flight produces a delta with just that flight.
    let mut moved = (*store.view().flights[0]).clone();
    moved.seen_at += 1;
    moved.pos.lat += 0.01;
    let hex = moved.hex.clone();
    store.apply(dispatch_server::frame::Arrived::now(
        dispatch_server::frame::Frame::Traffic {
            t: moved.seen_at,
            area: "test".into(),
            provider: "test".into(),
            fallback: false,
            aircraft: vec![moved],
        },
    ));
    store.cycle(false).await;
    let traffic = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(Ok(Message::Text(t))) = ws.next().await {
            if t.starts_with("{\"type\":\"traffic\"") {
                return serde_json::from_str::<Value>(&t).unwrap();
            }
        }
        panic!("socket closed")
    })
    .await
    .unwrap();
    assert_eq!(traffic["full"], false);
    let rows = traffic["flights"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "only the flight that moved");
    assert_eq!(rows[0][0], hex.as_str());
    assert!(traffic["sent_ms"].as_f64().unwrap() > 0.0);
    stop.cancel();
}

#[tokio::test]
async fn websocket_client_cap() {
    let (addr, _store, stop) = start().await;
    let mut keep = Vec::new();
    for _ in 0..4 {
        keep.push(
            tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
                .await
                .unwrap(),
        );
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let refused = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await;
    assert!(refused.is_err(), "fifth client is turned away with 503");
    stop.cancel();
}

#[tokio::test]
async fn mcp_tools_answer_from_the_same_picture() {
    let (addr, store, stop) = start().await;
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(format!("http://{addr}/mcp")),
    );
    let client = ClientConfig::default()
        .serve(transport)
        .await
        .expect("MCP handshake");

    let tools = client.list_all_tools().await.unwrap();
    let names: Vec<String> = tools.iter().map(|t| t.name.to_string()).collect();
    for n in [
        "ops_overview",
        "list_alerts",
        "flight_brief",
        "hazards_near",
        "airport_conditions",
        "advise_route",
        "acknowledge_alert",
    ] {
        assert!(names.iter().any(|x| x == n), "missing {n} in {names:?}");
    }

    let call = |name: &'static str, args: Value| {
        let params =
            CallToolRequestParams::new(name).with_arguments(serde_json::from_value(args).unwrap());
        client.call_tool(params)
    };
    let ov = call("ops_overview", json!({})).await.unwrap();
    let ov = ov.structured_content.unwrap();
    assert_eq!(
        ov["flights_tracked"].as_u64().unwrap() as usize,
        store.view().flights.len()
    );

    let list = call("list_alerts", json!({ "min_level": "warning", "limit": 3 }))
        .await
        .unwrap()
        .structured_content
        .unwrap();
    assert!(list["count"].as_u64().unwrap() <= 3);

    let route = call("advise_route", json!({ "from": "DEN", "to": "ORD" }))
        .await
        .unwrap()
        .structured_content
        .unwrap();
    assert!(route["recommendation"].as_str().unwrap().len() > 10);

    let bad = call("flight_brief", json!({ "flight": "NOSUCH9" }))
        .await
        .unwrap();
    assert_eq!(bad.is_error, Some(true));

    let id = list["alerts"][0]["id"].as_str().unwrap().to_string();
    let acked = call(
        "acknowledge_alert",
        json!({ "alert_id": id, "note": "advised crew" }),
    )
    .await
    .unwrap()
    .structured_content
    .unwrap();
    assert_eq!(acked["acknowledged_by"], "claude");

    client.cancel().await.ok();
    stop.cancel();
}

#[tokio::test]
async fn read_only_demo_refuses_acks_everywhere() {
    let (addr, store, stop) = start_with(true).await;
    let id = store.view().alerts[0].alert.id.clone();

    let r = reqwest::Client::new()
        .post(format!("http://{addr}/api/alerts/{id}/ack"))
        .json(&json!({ "by": "someone" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 403);
    assert!(store.view().alerts.iter().all(|a| a.ack.is_none()));

    // The WebSocket tells the console, which hides the ack buttons.
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    let Some(Ok(Message::Text(hello))) = ws.next().await else {
        panic!("no hello")
    };
    let hello: Value = serde_json::from_str(&hello).unwrap();
    assert_eq!(hello["read_only"], true);

    // MCP lists only the read-only tools, and reading still works.
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(format!("http://{addr}/mcp")),
    );
    let client = ClientConfig::default().serve(transport).await.unwrap();
    let tools = client.list_all_tools().await.unwrap();
    assert_eq!(tools.len(), 6);
    assert!(tools.iter().all(|t| t.name != "acknowledge_alert"));
    let params = CallToolRequestParams::new("acknowledge_alert")
        .with_arguments(serde_json::from_value(json!({ "alert_id": id, "note": "x" })).unwrap());
    assert!(client.call_tool(params).await.is_err());
    let ov = client
        .call_tool(CallToolRequestParams::new("ops_overview"))
        .await
        .unwrap();
    assert!(ov.structured_content.is_some());

    client.cancel().await.ok();
    stop.cancel();
}
