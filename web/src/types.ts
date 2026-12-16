// Wire types: mirror the Rust structs in dispatch-core and dispatch-server.

export type LatLon = { lat: number; lon: number };

export type HazardKind =
  | "convective"
  | "turbulence"
  | "icing"
  | "ifr"
  | "mountain_obscuration"
  | "ash"
  | "wind_shear"
  | "surface_wind"
  | "other";
export type Severity = "light" | "moderate" | "severe";
export type Level = "advisory" | "caution" | "warning";

export type Hazard = {
  id: string;
  source: "sigmet" | "convective_sigmet" | "airmet" | "g_airmet" | "international_sigmet" | "cwa";
  kind: HazardKind;
  severity: Severity;
  floor_ft: number;
  ceiling_ft: number;
  area: { ring: LatLon[] };
  valid_from: number;
  valid_to: number;
  label: string;
  raw: string | null;
};

export type Pirep = {
  id: string;
  pos: LatLon;
  alt_ft: number | null;
  obs_time: number;
  aircraft_type: string | null;
  turbulence: Severity | null;
  icing: Severity | null;
  urgent: boolean;
  raw: string;
};

/** [hex, callsign, lat, lon, alt_ft, gs_kt, track, type, vrate_fpm] */
export type Row = [string, string | null, number, number, number | null, number | null, number | null, string | null, number | null];

export type Flight = {
  hex: string;
  callsign: string | null;
  lat: number;
  lon: number;
  alt: number | null;
  gs: number | null;
  trk: number | null;
  type: string | null;
  vrate: number | null;
  /** Client clock (ms) when this position arrived, for dead reckoning. */
  at: number;
};

export type Cause =
  | { type: "area"; hazard_id: string; source: string; label: string }
  | { type: "pireps"; count: number; nearest_nm: number; newest_age_min: number }
  | { type: "squawk"; code: string; meaning: string };

export type ActiveAlert = {
  id: string;
  hex: string;
  callsign: string | null;
  kind: HazardKind;
  severity: Severity;
  level: Level;
  eta_min: number;
  entry: LatLon;
  entry_alt_ft: number;
  cause: Cause;
  summary: string;
  first_seen: number;
  updated_at: number;
  ack: { by: string; note: string | null; at: number; level: Level } | null;
};

export type Condition = "ok" | "degraded" | "down" | "waiting";

export type FeedView = {
  name: string;
  expected_every_s: number;
  last_success: number | null;
  last_error: string | null;
  consecutive_failures: number;
  records: number;
  provider: string | null;
  fallback: boolean;
  condition: Condition;
  age_s: number | null;
};

export type Percentiles = { count: number; p50: number; p95: number; p99: number; max: number };

export type Latency = {
  engine_cycle_ms: Percentiles;
  delta_cycle_ms: Percentiles;
  ingest_to_publish_ms: Percentiles;
};

export type Mode = { kind: "live" } | { kind: "replay"; file: string; speed: number };

export type ServerMessage =
  | { type: "hello"; t: number; mode: Mode; version: string; horizon_min: number; read_only?: boolean }
  | { type: "weather"; t: number; hazards: Hazard[]; pireps: Pirep[] }
  | { type: "traffic"; t: number; cycle: number; sent_ms: number; full: boolean; flights: Row[]; removed: string[] }
  | { type: "alerts"; t: number; alerts: ActiveAlert[] }
  | {
      type: "alert";
      t: number;
      event:
        | { event: "raised" | "acknowledged"; alert: ActiveAlert }
        | { event: "updated"; alert: ActiveAlert; escalated: boolean }
        | { event: "cleared"; id: string; hex: string; callsign: string | null };
    }
  | { type: "health"; t: number; feeds: FeedView[]; latency: Latency; areas: { name: string; aircraft: number; provider: string }[] }
  | { type: "resync"; skipped: number };

/** The static timeline `dispatchd export` writes for offline mode. */
export type Timeline = {
  source: string | null;
  start: number;
  end: number;
  every_s: number;
  horizon_min: number;
  weather: { t: number; hazards: Hazard[]; pireps: Pirep[] }[];
  /** Distinct alerts; frames point into this table. */
  alerts: ActiveAlert[];
  frames: { t: number; flights: Row[]; alerts: number[]; weather: number }[];
};

export type RouteOption = {
  name: string;
  cruise: string;
  distance_nm: number;
  extra_nm: number;
  extra_min: number;
  extra_fuel_lb: number;
  risk: number;
  risk_avoided: number;
  exposures: { label: string; kind: string; severity: string; enter_min: number; exit_min: number; minutes: number }[];
  path: [number, number][];
};

export type RouteReport = {
  from: string;
  to: string;
  depart_in_min: number;
  speed_kt: number;
  options: RouteOption[];
  recommendation: string;
};
