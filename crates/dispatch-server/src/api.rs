//! REST endpoints, health probes and the router that ties them to the
//! WebSocket and MCP services.

use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use dispatch_core::LatLon;
use metrics_exporter_prometheus::PrometheusHandle;
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;

use crate::ops::{self, App};
use crate::store::Condition;

#[derive(Clone)]
pub struct AppState {
    pub app: App,
    pub max_ws_clients: usize,
    pub stop: CancellationToken,
    pub metrics: Option<PrometheusHandle>,
}

struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

fn not_found(what: &str) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, format!("{what} not found"))
}

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, msg.into())
}

pub fn router(state: AppState, cors_origins: &[String], mcp: Option<Router<AppState>>) -> Router {
    let cors = if cors_origins.is_empty() || cors_origins.iter().any(|o| o == "*") {
        CorsLayer::new().allow_origin(Any)
    } else {
        let list: Vec<HeaderValue> = cors_origins.iter().filter_map(|o| o.parse().ok()).collect();
        CorsLayer::new().allow_origin(AllowOrigin::list(list))
    }
    .allow_methods([Method::GET, Method::POST])
    .allow_headers(Any);

    let api = Router::new()
        .route("/api/overview", get(overview))
        .route("/api/flights", get(flights))
        .route("/api/flights/{id}", get(flight))
        .route("/api/alerts", get(alerts))
        .route("/api/alerts/{id}/ack", post(ack))
        .route("/api/hazards", get(hazards))
        .route("/api/airports/{code}", get(airport))
        .route("/api/route", get(route))
        .route("/api/health", get(health))
        // Long-lived sockets and MCP streams must not be cut by the request
        // timeout, so it only wraps the plain REST routes.
        .layer(TimeoutLayer::with_status_code(
            StatusCode::GATEWAY_TIMEOUT,
            Duration::from_secs(10),
        ))
        .layer(CompressionLayer::new());

    let mut r = Router::new()
        .merge(api)
        .route("/ws", get(crate::ws::upgrade))
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(ready))
        .route("/metrics", get(metrics))
        .route("/", get(root));
    if let Some(mcp) = mcp {
        r = r.merge(mcp);
    }
    r.layer(cors)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn root() -> Json<serde_json::Value> {
    Json(json!({
        "service": "project-dispatch",
        "version": env!("CARGO_PKG_VERSION"),
        "endpoints": ["/ws", "/mcp", "/api/overview", "/api/flights", "/api/flights/{id}", "/api/alerts",
                      "/api/alerts/{id}/ack", "/api/hazards", "/api/airports/{code}", "/api/route",
                      "/api/health", "/healthz", "/readyz", "/metrics"],
    }))
}

async fn overview(State(s): State<AppState>) -> Json<ops::Overview> {
    Json(ops::overview(&s.app.store))
}

#[derive(Deserialize)]
struct FlightsQuery {
    /// min_lat,min_lon,max_lat,max_lon
    bbox: Option<String>,
    limit: Option<usize>,
}

async fn flights(
    State(s): State<AppState>,
    Query(q): Query<FlightsQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let view = s.app.store.view();
    let bbox = match q.bbox.as_deref() {
        None => None,
        Some(b) => {
            let v: Vec<f64> = b.split(',').filter_map(|x| x.trim().parse().ok()).collect();
            if v.len() != 4 {
                return Err(bad("bbox is min_lat,min_lon,max_lat,max_lon"));
            }
            Some(dispatch_core::geo::BBox {
                min_lat: v[0],
                min_lon: v[1],
                max_lat: v[2],
                max_lon: v[3],
            })
        }
    };
    let limit = q.limit.unwrap_or(5_000).min(20_000);
    let list: Vec<_> = view
        .flights
        .iter()
        .filter(|a| bbox.is_none_or(|b| b.contains(a.pos)))
        .take(limit)
        .collect();
    Ok(Json(
        json!({ "t": view.t, "count": list.len(), "flights": list }),
    ))
}

async fn flight(
    State(s): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ops::FlightBrief>, ApiError> {
    ops::flight_brief(&s.app.store, &id)
        .map(Json)
        .ok_or_else(|| not_found("flight"))
}

#[derive(Deserialize)]
struct AlertsQuery {
    level: Option<String>,
    kind: Option<String>,
}

async fn alerts(
    State(s): State<AppState>,
    Query(q): Query<AlertsQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let min = match q.level.as_deref() {
        None => None,
        Some(l) => {
            Some(ops::parse_level(l).ok_or_else(|| bad("level is advisory, caution or warning"))?)
        }
    };
    let store = &s.app.store;
    let now = store.clock.now();
    let view = store.view();
    let list: Vec<_> = view
        .alerts
        .iter()
        .filter(|a| min.is_none_or(|m| a.alert.level >= m))
        .filter(|a| q.kind.as_deref().is_none_or(|k| a.alert.kind.as_str() == k))
        .map(|a| ops::alert_view(a, now))
        .collect();
    Ok(Json(
        json!({ "t": now, "count": list.len(), "alerts": list }),
    ))
}

#[derive(Deserialize)]
struct AckBody {
    by: Option<String>,
    note: Option<String>,
}

async fn ack(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<AckBody>,
) -> Result<Json<ops::AlertView>, ApiError> {
    if s.app.read_only {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "this demo is read-only; run your own server to acknowledge alerts".into(),
        ));
    }
    let by = b.by.unwrap_or_else(|| "dispatcher".into());
    if by.len() > 64 || b.note.as_ref().is_some_and(|n| n.len() > 500) {
        return Err(bad("by is at most 64 characters and note at most 500"));
    }
    let store = &s.app.store;
    let a = store
        .acknowledge(&id, &by, b.note)
        .ok_or_else(|| not_found("alert"))?;
    Ok(Json(ops::alert_view(&a, store.clock.now())))
}

#[derive(Deserialize)]
struct NearQuery {
    lat: Option<f64>,
    lon: Option<f64>,
    airport: Option<String>,
    radius_nm: Option<f64>,
}

async fn hazards(
    State(s): State<AppState>,
    Query(q): Query<NearQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let store = &s.app.store;
    let center = match (&q.airport, q.lat, q.lon) {
        (Some(code), _, _) => dispatch_core::route::find_airport(code)
            .map(|a| a.pos)
            .ok_or_else(|| not_found("airport"))?,
        (None, Some(lat), Some(lon)) => LatLon::new(lat, lon),
        _ => {
            // No point: the whole weather layer.
            let idx = store.index();
            let now = store.clock.now();
            return Ok(Json(json!({
                "t": now,
                "hazards": crate::store::visible_hazards(&idx, now),
                "pireps": idx.pireps(),
            })));
        }
    };
    if !center.is_valid() {
        return Err(bad("lat/lon out of range"));
    }
    let r = q.radius_nm.unwrap_or(100.0).clamp(1.0, 500.0);
    Ok(Json(
        serde_json::to_value(ops::hazards_near(store, center, r, None)).unwrap_or_default(),
    ))
}

async fn airport(
    State(s): State<AppState>,
    Path(code): Path<String>,
) -> Result<Json<ops::AirportConditions>, ApiError> {
    ops::airport_conditions(&s.app, &code)
        .await
        .map(Json)
        .map_err(|e| ApiError(StatusCode::NOT_FOUND, e))
}

#[derive(Deserialize)]
struct RouteQuery {
    from: String,
    to: String,
    fl: Option<u32>,
    speed: Option<f64>,
    depart_in: Option<u32>,
}

async fn route(
    State(s): State<AppState>,
    Query(q): Query<RouteQuery>,
) -> Result<Json<ops::RouteReport>, ApiError> {
    s.app
        .route(
            q.from,
            q.to,
            q.fl.unwrap_or(360),
            q.speed.unwrap_or(450.0),
            q.depart_in.unwrap_or(0).min(360),
        )
        .await
        .map(Json)
        .map_err(|e| match e {
            ops::RouteFailure::Busy => ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "route scoring is busy; try again in a moment".into(),
            ),
            ops::RouteFailure::Bad(m) => bad(m),
            ops::RouteFailure::Internal => ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "route scoring failed".into(),
            ),
        })
}

async fn health(State(s): State<AppState>) -> Json<ops::Health> {
    Json(ops::health(&s.app.store))
}

/// Ready once the picture has something in it. A feed being down doesn't
/// make us unready (we serve what we have and say so in /api/health); having
/// nothing at all does.
async fn ready(State(s): State<AppState>) -> Response {
    let store = &s.app.store;
    let now = store.clock.now();
    let feeds = store.health.view(now);
    let has_traffic = feeds
        .iter()
        .any(|f| f.status.name == "adsb" && f.status.last_success.is_some());
    let has_weather = feeds
        .iter()
        .any(|f| f.status.name == "awc.airsigmet" && f.status.last_success.is_some());
    if has_traffic && has_weather {
        (StatusCode::OK, "ready").into_response()
    } else {
        let overall = store.health.overall(now);
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ready": false, "traffic": has_traffic, "weather": has_weather, "status": overall == Condition::Ok })),
        )
            .into_response()
    }
}

async fn metrics(State(s): State<AppState>) -> Response {
    match &s.metrics {
        Some(h) => ([("content-type", "text/plain; version=0.0.4")], h.render()).into_response(),
        None => (StatusCode::NOT_FOUND, "metrics disabled").into_response(),
    }
}
