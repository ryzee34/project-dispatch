//! An MCP server over Streamable HTTP, mounted at `/mcp`, so Claude Code (or
//! any MCP client) can work the board as a dispatcher's copilot:
//!
//! ```sh
//! claude mcp add --transport http dispatch https://<host>/mcp
//! ```
//!
//! The tools call the same `ops` functions as the REST API, against the same
//! published view, so Claude and the map always agree.

use dispatch_core::LatLon;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{Json, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::ops::{self, App};

const INSTRUCTIONS: &str = "Live flight-operations picture for US airspace: ADS-B traffic, SIGMETs, \
G-AIRMETs and PIREPs, with an alert engine that projects each flight 30 minutes ahead. \
Start with ops_overview. Use flight_brief before advising on a specific flight. \
Alerts are decision support for a licensed dispatcher, not instructions to a crew: \
say what the data shows, how old it is, and leave the call to the human. \
Flight levels are pressure altitude in hundreds of feet (FL350 = 35,000 ft).";

#[derive(Clone)]
pub struct DispatchMcp {
    app: App,
    tool_router: ToolRouter<Self>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AlertsArgs {
    /// Only alerts at or above this level: "advisory", "caution" or "warning".
    pub min_level: Option<String>,
    /// Only this hazard kind: turbulence, icing, convective, ash, wind_shear, other.
    pub kind: Option<String>,
    /// Include alerts a dispatcher already acknowledged. Default true.
    pub include_acknowledged: Option<bool>,
    /// Maximum alerts to return. Default 25.
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FlightArgs {
    /// Callsign (UAL1542), ICAO hex (a4b1c2) or registration (N37502).
    pub flight: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct NearArgs {
    /// Airport code (KDEN or DEN). Use this or lat/lon.
    pub airport: Option<String>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    /// Search radius in nautical miles. Default 100, max 500.
    pub radius_nm: Option<f64>,
    /// Only hazards and reports overlapping this flight level band, e.g. 300.
    pub min_fl: Option<u32>,
    pub max_fl: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AirportArgs {
    /// Airport code, ICAO (KORD) or IATA (ORD).
    pub airport: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RouteArgs {
    /// Origin airport code.
    pub from: String,
    /// Destination airport code.
    pub to: String,
    /// Planned cruise flight level, e.g. 360. Default 360.
    pub cruise_fl: Option<u32>,
    /// True airspeed in knots. Default 450.
    pub speed_kt: Option<f64>,
    /// Minutes from now until departure. Default 0.
    pub depart_in_min: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AckArgs {
    /// The alert id, as listed by list_alerts.
    pub alert_id: String,
    /// What was done, e.g. "crew advised, requesting FL340".
    pub note: String,
}

#[derive(Debug, serde::Serialize, JsonSchema)]
pub struct AlertList {
    pub data_time: i64,
    pub count: usize,
    pub alerts: Vec<ops::AlertView>,
}

#[tool_router]
impl DispatchMcp {
    pub fn new(app: App) -> Self {
        let mut tool_router = Self::tool_router();
        if app.read_only {
            // A public demo lists only tools that can't change the board.
            tool_router.remove_route("acknowledge_alert");
        }
        Self { app, tool_router }
    }

    #[tool(
        description = "Snapshot of the whole operation: flights tracked, alert counts by level, feed health and data age, and the ten most urgent alerts. Call this first.",
        annotations(title = "Ops overview", read_only_hint = true, open_world_hint = false)
    )]
    async fn ops_overview(&self) -> Json<ops::Overview> {
        Json(ops::overview(&self.app.store))
    }

    #[tool(
        description = "Active alerts, most urgent first. Each says which flight, what hazard, how many minutes until it gets there, and at what altitude.",
        annotations(title = "List alerts", read_only_hint = true, open_world_hint = false)
    )]
    async fn list_alerts(
        &self,
        Parameters(a): Parameters<AlertsArgs>,
    ) -> Result<Json<AlertList>, String> {
        let min = match a.min_level.as_deref() {
            Some(l) => {
                Some(ops::parse_level(l).ok_or("min_level is advisory, caution or warning")?)
            }
            None => None,
        };
        let store = &self.app.store;
        let now = store.clock.now();
        let view = store.view();
        let alerts: Vec<ops::AlertView> = view
            .alerts
            .iter()
            .filter(|x| min.is_none_or(|m| x.alert.level >= m))
            .filter(|x| a.kind.as_deref().is_none_or(|k| x.alert.kind.as_str() == k))
            .filter(|x| a.include_acknowledged.unwrap_or(true) || x.ack.is_none())
            .take(a.limit.unwrap_or(25).min(200))
            .map(|x| ops::alert_view(x, now))
            .collect();
        Ok(Json(AlertList {
            data_time: now,
            count: alerts.len(),
            alerts,
        }))
    }

    #[tool(
        description = "Everything known about one flight: position, altitude, speed, nearest airport, its projected path for the next 30 minutes, its alerts, and nearby moderate-or-worse pilot reports.",
        annotations(title = "Flight brief", read_only_hint = true, open_world_hint = false)
    )]
    async fn flight_brief(
        &self,
        Parameters(a): Parameters<FlightArgs>,
    ) -> Result<Json<ops::FlightBrief>, String> {
        ops::flight_brief(&self.app.store, &a.flight).map(Json).ok_or_else(|| {
            format!("no airborne flight matching {:?} in the current picture (coverage is the watched US areas)", a.flight)
        })
    }

    #[tool(
        description = "SIGMETs, AIRMETs, G-AIRMETs and pilot reports around an airport or a point, optionally limited to a flight level band.",
        annotations(title = "Hazards near", read_only_hint = true, open_world_hint = false)
    )]
    async fn hazards_near(
        &self,
        Parameters(a): Parameters<NearArgs>,
    ) -> Result<Json<ops::AreaReport>, String> {
        let center = match (&a.airport, a.lat, a.lon) {
            (Some(code), _, _) => dispatch_core::route::find_airport(code)
                .map(|x| x.pos)
                .ok_or(format!("unknown airport {code:?}"))?,
            (None, Some(lat), Some(lon)) => LatLon::new(lat, lon),
            _ => return Err("give an airport, or both lat and lon".into()),
        };
        if !center.is_valid() {
            return Err("lat/lon out of range".into());
        }
        let band = match (a.min_fl, a.max_fl) {
            (None, None) => None,
            (lo, hi) => Some((lo.unwrap_or(0) as i32 * 100, hi.unwrap_or(600) as i32 * 100)),
        };
        Ok(Json(ops::hazards_near(
            &self.app.store,
            center,
            a.radius_nm.unwrap_or(100.0).clamp(1.0, 500.0),
            band,
        )))
    }

    #[tool(
        description = "Current surface conditions at an airport: latest METAR with flight category, wind and ceiling, plus hazards and pilot reports within 60 nm.",
        annotations(
            title = "Airport conditions",
            read_only_hint = true,
            open_world_hint = true
        )
    )]
    async fn airport_conditions(
        &self,
        Parameters(a): Parameters<AirportArgs>,
    ) -> Result<Json<ops::AirportConditions>, String> {
        ops::airport_conditions(&self.app, &a.airport)
            .await
            .map(Json)
    }

    #[tool(
        description = "Scores a great-circle route between two airports against the hazards in force at departure time, then tries 2,000 and 4,000 ft higher and lower and lateral doglegs up to 160 nm either side. Returns the options best first, with extra distance, time and fuel versus hazard minutes avoided.",
        annotations(title = "Advise route", read_only_hint = true, open_world_hint = false)
    )]
    async fn advise_route(
        &self,
        Parameters(a): Parameters<RouteArgs>,
    ) -> Result<Json<ops::RouteReport>, String> {
        self.app
            .route(
                a.from,
                a.to,
                a.cruise_fl.unwrap_or(360),
                a.speed_kt.unwrap_or(450.0),
                a.depart_in_min.unwrap_or(0).min(360),
            )
            .await
            .map(Json)
            .map_err(|e| match e {
                ops::RouteFailure::Busy => "route scoring is busy; try again in a moment".into(),
                ops::RouteFailure::Bad(m) => m,
                ops::RouteFailure::Internal => "route scoring failed".into(),
            })
    }

    #[tool(
        description = "Marks an alert as handled, with a note that shows on the dispatcher's board. The alert stays visible and re-opens if it escalates. Only do this when the user asks you to.",
        annotations(
            title = "Acknowledge alert",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn acknowledge_alert(
        &self,
        Parameters(a): Parameters<AckArgs>,
    ) -> Result<Json<ops::AlertView>, String> {
        if a.note.trim().is_empty() || a.note.len() > 500 {
            return Err("note is required, at most 500 characters".into());
        }
        let store = &self.app.store;
        store
            .acknowledge(&a.alert_id, "claude", Some(a.note))
            .map(|x| Json(ops::alert_view(&x, store.clock.now())))
            .ok_or_else(|| format!("no active alert {:?}", a.alert_id))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for DispatchMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "project-dispatch",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(INSTRUCTIONS)
    }
}

/// The `/mcp` route. `public_hosts` are added to the Host allowlist (DNS
/// rebinding protection is on by default and only admits loopback).
pub fn router(
    app: App,
    public_hosts: &[String],
    stop: tokio_util::sync::CancellationToken,
) -> axum::Router<crate::api::AppState> {
    let mut hosts = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];
    hosts.extend(public_hosts.iter().cloned());
    let config = StreamableHttpServerConfig::default()
        .with_allowed_hosts(hosts)
        .with_json_response(true)
        .with_cancellation_token(stop.child_token());
    let service: StreamableHttpService<DispatchMcp, LocalSessionManager> =
        StreamableHttpService::new(
            move || Ok(DispatchMcp::new(app.clone())),
            Default::default(),
            config,
        );
    axum::Router::new().route_service("/mcp", service)
}
