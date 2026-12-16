// The console's data layer: a live WebSocket to dispatchd, with a recorded
// timeline as the fallback while the free-tier server is asleep. Components
// read it through useSyncExternalStore.

import type { ActiveAlert, FeedView, Flight, Hazard, Latency, Mode, Pirep, Row, ServerMessage, Timeline } from "./types";

export type Source =
  | { kind: "connecting" }
  | { kind: "live"; mode: Mode }
  | { kind: "recorded"; label: string };

export type State = {
  source: Source;
  /** Data time (unix s) at `clockAt` (client ms). */
  dataTime: number;
  clockAt: number;
  flights: Map<string, Flight>;
  hazards: Hazard[];
  pireps: Pirep[];
  alerts: ActiveAlert[];
  feeds: FeedView[];
  latency: Latency | null;
  horizonMin: number;
  lastTraffic: number;
  liveError: string | null;
  /** The server refuses acknowledgements (public demo). */
  readOnly: boolean;
  version: number;
};

const LEVEL_RANK = { warning: 3, caution: 2, advisory: 1 } as const;

export function sortAlerts(a: ActiveAlert[]): ActiveAlert[] {
  return [...a].sort(
    (x, y) => LEVEL_RANK[y.level] - LEVEL_RANK[x.level] || x.eta_min - y.eta_min || x.id.localeCompare(y.id),
  );
}

export function rowToFlight(r: Row, at: number): Flight {
  return { hex: r[0], callsign: r[1], lat: r[2], lon: r[3], alt: r[4], gs: r[5], trk: r[6], type: r[7], vrate: r[8], at };
}

export const API_BASE: string = (import.meta.env.VITE_API_URL as string | undefined)?.replace(/\/$/, "") ?? "";
/** Live mode needs a server: VITE_API_URL at build time, or same-origin in dev. */
export const LIVE_ENABLED = Boolean(API_BASE) || import.meta.env.DEV;

function wsUrl(base: string): string {
  if (!base) {
    const { protocol, host } = window.location;
    return `${protocol === "https:" ? "wss" : "ws"}://${host}/ws`;
  }
  return base.replace(/^http/, "ws") + "/ws";
}

export class Feed {
  state: State = {
    source: { kind: "connecting" },
    dataTime: Date.now() / 1000,
    clockAt: Date.now(),
    flights: new Map(),
    hazards: [],
    pireps: [],
    alerts: [],
    feeds: [],
    latency: null,
    horizonMin: 30,
    lastTraffic: 0,
    liveError: null,
    readOnly: false,
    version: 0,
  };
  private listeners = new Set<() => void>();
  private retry = 0;
  private timeline: Timeline | null = null;
  private timelineTimer: number | null = null;
  private frameIndex = 0;
  private fallbackTimer: number | null = null;
  private pending = false;

  constructor(private readonly liveEnabled: boolean, private readonly base: string) {}

  subscribe = (fn: () => void) => {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  };

  getSnapshot = () => this.state;

  /** Batches bursts of messages into one React update per animation frame. */
  private emit() {
    if (this.pending) return;
    this.pending = true;
    requestAnimationFrame(() => {
      this.pending = false;
      this.state = { ...this.state, version: this.state.version + 1 };
      this.listeners.forEach((l) => l());
    });
  }

  /** Data time now, advanced by the client clock since the last update. */
  now(): number {
    return this.state.dataTime + (Date.now() - this.state.clockAt) / 1000;
  }

  start() {
    if (this.liveEnabled) {
      this.connect();
      // Free hosting sleeps when idle and takes up to a minute to wake: show
      // the recording meanwhile, and switch over when the socket opens.
      this.fallbackTimer = window.setTimeout(() => {
        if (this.state.source.kind !== "live") void this.playRecording();
      }, 6000);
    } else {
      void this.playRecording();
    }
  }

  private connect() {
    const ws = new WebSocket(wsUrl(this.base));
    ws.onopen = () => {
      this.retry = 0;
      this.state.liveError = null;
    };
    ws.onmessage = (e) => this.onMessage(JSON.parse(e.data as string) as ServerMessage);
    ws.onclose = () => {
      if (this.state.source.kind === "live") {
        this.state.source = { kind: "connecting" };
        this.state.liveError = "connection lost, reconnecting";
        this.emit();
        window.setTimeout(() => {
          if (this.state.source.kind !== "live") void this.playRecording();
        }, 8000);
      }
      // Exponential backoff with full jitter, capped at 30 s.
      const ceiling = Math.min(30_000, 1000 * 2 ** this.retry++);
      window.setTimeout(() => this.connect(), Math.random() * ceiling + 500);
    };
  }

  private setTime(t: number) {
    this.state.dataTime = t;
    this.state.clockAt = Date.now();
  }

  private onMessage(m: ServerMessage) {
    const s = this.state;
    switch (m.type) {
      case "hello":
        this.stopRecording();
        if (this.fallbackTimer) window.clearTimeout(this.fallbackTimer);
        s.source = { kind: "live", mode: m.mode };
        s.horizonMin = m.horizon_min;
        s.readOnly = m.read_only ?? false;
        s.flights = new Map();
        this.setTime(m.t);
        break;
      case "weather":
        s.hazards = m.hazards;
        s.pireps = m.pireps;
        break;
      case "traffic": {
        const at = Date.now();
        if (m.full) s.flights = new Map();
        else s.flights = new Map(s.flights);
        for (const r of m.flights) s.flights.set(r[0], rowToFlight(r, at));
        for (const hex of m.removed) s.flights.delete(hex);
        s.lastTraffic = at;
        this.setTime(m.t);
        break;
      }
      case "alerts":
        s.alerts = sortAlerts(m.alerts);
        break;
      case "alert": {
        const ev = m.event;
        if (ev.event === "cleared") s.alerts = s.alerts.filter((a) => a.id !== ev.id);
        else s.alerts = sortAlerts([...s.alerts.filter((a) => a.id !== ev.alert.id), ev.alert]);
        break;
      }
      case "health":
        s.feeds = m.feeds;
        s.latency = m.latency;
        break;
      case "resync":
        break;
    }
    this.emit();
  }

  private stopRecording() {
    if (this.timelineTimer) window.clearInterval(this.timelineTimer);
    this.timelineTimer = null;
  }

  private async playRecording() {
    if (this.state.source.kind === "recorded" || this.state.source.kind === "live") return;
    try {
      if (!this.timeline) {
        const r = await fetch(`${import.meta.env.BASE_URL}replay.json`);
        if (!r.ok) throw new Error(`replay.json: HTTP ${r.status}`);
        this.timeline = (await r.json()) as Timeline;
      }
    } catch (e) {
      this.state.liveError = `no recording available (${String(e)})`;
      this.emit();
      return;
    }
    // The socket may have opened while the recording was loading.
    if ((this.state.source as Source).kind === "live") return;
    const tl = this.timeline;
    const when = new Date(tl.start * 1000).toUTCString().replace(/:\d\d GMT$/, "Z");
    // Until a real recording is committed, the bundled one is synthetic: say so.
    const synthetic = tl.source?.includes("synth") ?? false;
    this.state.source = { kind: "recorded", label: synthetic ? `synthetic demo data, ${when}` : when };
    this.state.horizonMin = tl.horizon_min;
    this.state.feeds = [];
    this.state.latency = null;
    this.frameIndex = 0;
    this.showFrame();
    this.timelineTimer = window.setInterval(() => this.showFrame(), tl.every_s * 1000);
  }

  private showFrame() {
    const tl = this.timeline;
    if (!tl || tl.frames.length === 0) return;
    const f = tl.frames[this.frameIndex % tl.frames.length];
    this.frameIndex += 1;
    const at = Date.now();
    const s = this.state;
    s.flights = new Map(f.flights.map((r) => [r[0], rowToFlight(r, at)]));
    s.alerts = sortAlerts(f.alerts.map((i) => tl.alerts[i]));
    const w = tl.weather[f.weather];
    if (w) {
      s.hazards = w.hazards;
      s.pireps = w.pireps;
    }
    s.lastTraffic = at;
    this.setTime(f.t);
    this.emit();
  }

  async acknowledge(id: string, note: string): Promise<string | null> {
    if (this.state.source.kind !== "live") return "acknowledging needs the live server";
    const r = await fetch(`${this.base}/api/alerts/${encodeURIComponent(id)}/ack`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ by: "console", note: note || null }),
    });
    return r.ok ? null : `ack failed: HTTP ${r.status}`;
  }
}

/** Dead-reckons a flight to `nowMs` along its track, like the server's engine. */
export function reckon(f: Flight, nowMs: number, minutesAhead = 0): { lat: number; lon: number } {
  if (f.gs == null || f.trk == null || f.gs < 60) return { lat: f.lat, lon: f.lon };
  const hours = Math.max(0, (nowMs - f.at) / 3_600_000) + minutesAhead / 60;
  return destination(f.lat, f.lon, f.trk, f.gs * hours);
}

export function destination(lat: number, lon: number, brgDeg: number, nm: number) {
  const R = 3440.065;
  const d = nm / R;
  const b = (brgDeg * Math.PI) / 180;
  const la1 = (lat * Math.PI) / 180;
  const lo1 = (lon * Math.PI) / 180;
  const la2 = Math.asin(Math.sin(la1) * Math.cos(d) + Math.cos(la1) * Math.sin(d) * Math.cos(b));
  const lo2 = lo1 + Math.atan2(Math.sin(b) * Math.sin(d) * Math.cos(la1), Math.cos(d) - Math.sin(la1) * Math.sin(la2));
  return { lat: (la2 * 180) / Math.PI, lon: (((lo2 * 180) / Math.PI + 540) % 360) - 180 };
}

export function flightLevel(ft: number | null | undefined): string {
  if (ft == null) return "—";
  return ft >= 18000 ? `FL${String(Math.round(ft / 100)).padStart(3, "0")}` : `${ft.toLocaleString()} ft`;
}
