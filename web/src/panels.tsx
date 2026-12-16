import { useEffect, useMemo, useState } from "react";
import type { Feed, State } from "./feed";
import { API_BASE, LIVE_ENABLED, flightLevel } from "./feed";
import type { ActiveAlert, FeedView, Level, RouteReport } from "./types";
import { utc } from "./Chart";
import { C, hazardColor } from "./theme";

// Briefing-style abbreviations, as on an AWC hazard product.
const SEV: Record<string, string> = { light: "LGT", moderate: "MOD", severe: "SEV" };
const KIND: Record<string, string> = {
  convective: "TS",
  turbulence: "TURB",
  icing: "ICE",
  ash: "ASH",
  ifr: "IFR",
  mountain_obscuration: "MTN OBSC",
  wind_shear: "LLWS",
};

const FEED_LABEL: Record<string, string> = {
  adsb: "ADS-B",
  "awc.airsigmet": "SIGMET",
  "awc.gairmet": "G-AIRMET",
  "awc.pirep": "PIREP",
  "awc.metar": "METAR",
};

function age(s: number | null): string {
  if (s == null) return "—";
  if (s < 90) return `${s}s`;
  if (s < 5400) return `${Math.round(s / 60)}m`;
  return `${Math.round(s / 3600)}h`;
}

export function TopBar({ feed, state }: { feed: Feed; state: State }) {
  const [, force] = useState(0);
  useEffect(() => {
    const id = window.setInterval(() => force((n) => n + 1), 1000);
    return () => window.clearInterval(id);
  }, []);
  const src = state.source;
  const counts = useMemo(() => {
    const c = { warning: 0, caution: 0, advisory: 0 };
    for (const a of state.alerts) c[a.level] += 1;
    return c;
  }, [state.alerts]);
  return (
    <header className="topbar">
      <div className="brand">
        <span className="wordmark">DISPATCH</span>
        <span className="sub">flight ops board · contiguous US</span>
      </div>
      <div className="status">
        <span className={`source ${src.kind}`}>
          <i />
          {src.kind === "live" && (src.mode.kind === "live" ? "LIVE" : `REPLAY ${src.mode.speed}×`)}
          {src.kind === "recorded" && "RECORDED"}
          {src.kind === "connecting" && "CONNECTING"}
        </span>
        <span className="clock mono" title="Data time, UTC">
          {utc(feed.now())}
        </span>
        <span className="counts mono">
          <b>{state.flights.size.toLocaleString()}</b> tracked
          <span className="pill warning">{counts.warning}</span>
          <span className="pill caution">{counts.caution}</span>
          <span className="pill advisory">{counts.advisory}</span>
        </span>
      </div>
      <FeedLights feeds={state.feeds} state={state} />
    </header>
  );
}

function FeedLights({ feeds, state }: { feeds: FeedView[]; state: State }) {
  if (state.source.kind === "recorded") {
    return (
      <div className="feeds mono dim" title="Live server asleep or unreachable; playing a recording">
        recorded {state.source.label}{LIVE_ENABLED ? " · waking live server…" : ""}
      </div>
    );
  }
  return (
    <div className="feeds">
      {feeds.map((f) => (
        <span
          key={f.name}
          className={`feed ${f.condition}`}
          title={`${f.name}: ${f.condition}${f.provider ? ` via ${f.provider}` : ""}${f.fallback ? " (fallback)" : ""}${f.last_error ? `\nlast error: ${f.last_error}` : ""}`}
        >
          <i />
          {FEED_LABEL[f.name] ?? f.name}
          <span className="mono dim">{age(f.age_s)}</span>
        </span>
      ))}
      {state.latency && state.latency.ingest_to_publish_ms.count > 0 && (
        <span className="feed latency mono" title="Server time from a feed response arriving to the update going out on the socket">
          p99 {state.latency.ingest_to_publish_ms.p99.toFixed(0)} ms
        </span>
      )}
    </div>
  );
}

type Filter = "all" | Level | "open";

export function AlertBoard({
  feed,
  state,
  selected,
  onPick,
}: {
  feed: Feed;
  state: State;
  selected: string | null;
  onPick: (a: ActiveAlert) => void;
}) {
  const [filter, setFilter] = useState<Filter>("all");
  const [err, setErr] = useState<string | null>(null);
  const list = state.alerts.filter((a) =>
    filter === "all" ? true : filter === "open" ? !a.ack : a.level === filter,
  );
  const live = state.source.kind === "live";
  return (
    <section className="board">
      <div className="board-head">
        <h2>Alerts</h2>
        <div className="chips">
          {(["all", "warning", "caution", "open"] as Filter[]).map((f) => (
            <button key={f} className={filter === f ? "on" : ""} onClick={() => setFilter(f)}>
              {f === "open" ? "unacked" : f}
            </button>
          ))}
        </div>
      </div>
      {err && <div className="err">{err}</div>}
      <ol className="alerts">
        {list.slice(0, 200).map((a) => (
          <li
            key={a.id}
            className={`alert ${a.level} ${a.hex === selected ? "sel" : ""} ${a.ack ? "acked" : ""}`}
            onClick={() => onPick(a)}
          >
            <span className="eta mono">{a.eta_min === 0 ? "NOW" : `${a.eta_min}m`}</span>
            <span className="who mono">{a.callsign ?? a.hex.toUpperCase()}</span>
            <span className="what">
              <i style={{ background: a.cause.type === "squawk" ? C.magenta : hazardColor(a.kind) }} />
              <b>{a.cause.type === "squawk" ? a.cause.code : `${SEV[a.severity]} ${KIND[a.kind] ?? a.kind}`}</b>
              <span className="dim" title={a.summary}>
                {a.cause.type === "area" ? a.cause.label : a.cause.type === "pireps" ? `${a.cause.count} PIREP${a.cause.count > 1 ? "s" : ""}` : a.cause.meaning}
              </span>
            </span>
            <span className="fl mono">{flightLevel(a.entry_alt_ft)}</span>
            {a.ack ? (
              <span className="ackd mono" title={a.ack.note ?? ""}>
                ✓ {a.ack.by}
              </span>
            ) : (
              live &&
              !state.readOnly && (
                <button
                  className="ack"
                  onClick={async (e) => {
                    e.stopPropagation();
                    setErr(await feed.acknowledge(a.id, ""));
                  }}
                >
                  ack
                </button>
              )
            )}
          </li>
        ))}
        {list.length === 0 && <li className="empty">No alerts{filter !== "all" ? " in this filter" : ""}. Smooth air.</li>}
      </ol>
    </section>
  );
}

type Brief = {
  near: { icao: string; name: string; distance_nm: number; bearing_from_deg: number } | null;
  pireps_nearby: { raw: string; distance_nm: number; age_min: number; turbulence: string | null; icing: string | null; altitude: string | null }[];
  position_age_s: number;
  registration: string | null;
};

export function FlightCard({ state, hex, onClose }: { state: State; hex: string; onClose: () => void }) {
  const f = state.flights.get(hex);
  const [brief, setBrief] = useState<Brief | null>(null);
  const live = state.source.kind === "live";
  useEffect(() => {
    setBrief(null);
    if (!live) return;
    const ctl = new AbortController();
    fetch(`${API_BASE}/api/flights/${hex}`, { signal: ctl.signal })
      .then((r) => (r.ok ? r.json() : null))
      .then(setBrief)
      .catch(() => {});
    return () => ctl.abort();
  }, [hex, live]);
  if (!f) {
    return (
      <section className="card">
        <button className="close" onClick={onClose} aria-label="Close">×</button>
        <p className="dim">{hex} has left the picture.</p>
      </section>
    );
  }
  const alerts = state.alerts.filter((a) => a.hex === hex);
  return (
    <section className="card">
      <button className="close" onClick={onClose} aria-label="Close">×</button>
      <h3 className="mono">
        {f.callsign ?? f.hex} <span className="dim">{f.type ?? ""}</span>
      </h3>
      <div className="card-grid mono">
        <div><label>ALT</label>{flightLevel(f.alt)}</div>
        <div><label>GS</label>{f.gs ?? "—"} kt</div>
        <div><label>TRK</label>{f.trk ?? "—"}°</div>
        <div><label>V/S</label>{f.vrate ? `${f.vrate > 0 ? "+" : ""}${f.vrate}` : "level"}</div>
      </div>
      <div className="mono dim small">
        {f.lat.toFixed(3)}, {f.lon.toFixed(3)} · icao {f.hex}
        {brief?.registration ? ` · ${brief.registration}` : ""}
        {brief?.near && ` · ${brief.near.distance_nm} nm from ${brief.near.icao}`}
      </div>
      {alerts.length > 0 ? (
        <ul className="card-alerts">
          {alerts.map((a) => (
            <li key={a.id} className={a.level}>
              {a.summary}
              {a.ack && <span className="dim"> · acked by {a.ack.by}{a.ack.note ? `: ${a.ack.note}` : ""}</span>}
            </li>
          ))}
        </ul>
      ) : (
        <p className="dim small">Nothing on the projected path for the next {state.horizonMin} minutes.</p>
      )}
      {brief && brief.pireps_nearby.length > 0 && (
        <>
          <h4>Pilot reports nearby</h4>
          <ul className="pireps mono small">
            {brief.pireps_nearby.slice(0, 4).map((p, i) => (
              <li key={i} title={p.raw}>
                {p.altitude ?? "—"} {p.turbulence ? `TB ${p.turbulence}` : ""} {p.icing ? `IC ${p.icing}` : ""} · {p.distance_nm} nm · {p.age_min}m ago
              </li>
            ))}
          </ul>
        </>
      )}
    </section>
  );
}

export function RouteCheck({ state, onRoute }: { state: State; onRoute: (r: RouteReport | null) => void }) {
  const [from, setFrom] = useState("KDEN");
  const [to, setTo] = useState("KORD");
  const [fl, setFl] = useState("360");
  const [busy, setBusy] = useState(false);
  const [rep, setRep] = useState<RouteReport | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const live = state.source.kind === "live";
  const run = async () => {
    setBusy(true);
    setErr(null);
    try {
      const q = new URLSearchParams({ from, to, fl });
      const r = await fetch(`${API_BASE}/api/route?${q}`);
      const body = await r.json();
      if (!r.ok) throw new Error(body.error ?? `HTTP ${r.status}`);
      setRep(body);
      onRoute(body);
    } catch (e) {
      setErr(String(e instanceof Error ? e.message : e));
      onRoute(null);
    } finally {
      setBusy(false);
    }
  };
  return (
    <section className="route">
      <h2>Route check</h2>
      <p className="dim small">
        Scores the great circle against the hazards in force, then tries ±2,000 and ±4,000 ft and doglegs up to 160 nm
        either side, weighing hazard minutes against fuel.
      </p>
      <form
        className="route-form"
        onSubmit={(e) => {
          e.preventDefault();
          void run();
        }}
      >
        <input value={from} onChange={(e) => setFrom(e.target.value.toUpperCase())} aria-label="From" maxLength={4} />
        <span>→</span>
        <input value={to} onChange={(e) => setTo(e.target.value.toUpperCase())} aria-label="To" maxLength={4} />
        <span>FL</span>
        <input value={fl} onChange={(e) => setFl(e.target.value.replace(/\D/g, ""))} aria-label="Flight level" maxLength={3} className="fl" />
        <button disabled={!live || busy}>{busy ? "…" : "Score"}</button>
      </form>
      {!live && (
        <p className="dim small">
          Route scoring runs on the live server{LIVE_ENABLED ? ", which is waking up" : ", which this build does not point at"}.
        </p>
      )}
      {err && <div className="err">{err}</div>}
      {rep && (
        <>
          <p className="rec">{rep.recommendation}</p>
          <table className="opts mono">
            <thead>
              <tr>
                <th>option</th>
                <th>risk</th>
                <th>+nm</th>
                <th>+lb</th>
              </tr>
            </thead>
            <tbody>
              {rep.options.map((o, i) => (
                <tr key={o.name} className={i === 0 ? "best" : o.name === "filed" ? "filed" : ""} title={o.exposures.map((e) => `${e.label}: ${e.minutes} min`).join("\n")}>
                  <td>{o.name === "filed" ? `filed ${o.cruise}` : o.name.startsWith("FL") ? o.name : `${o.name} ${o.cruise}`}</td>
                  <td>{o.risk.toFixed(1)}</td>
                  <td>{o.extra_nm > 0 ? `+${o.extra_nm.toFixed(0)}` : "0"}</td>
                  <td>{o.extra_fuel_lb > 0 ? `+${o.extra_fuel_lb.toFixed(0)}` : "0"}</td>
                </tr>
              ))}
            </tbody>
          </table>
          <button className="link" onClick={() => { setRep(null); onRoute(null); }}>clear</button>
        </>
      )}
    </section>
  );
}

export function Copilot({ readOnly }: { readOnly: boolean }) {
  const url = API_BASE ? `${API_BASE}/mcp` : `${window.location.origin}/mcp`;
  const cmd = `claude mcp add --transport http dispatch ${url}`;
  const [copied, setCopied] = useState(false);
  return (
    <section className="copilot">
      <h2>Claude as copilot</h2>
      <p className="small">
        The server speaks the Model Context Protocol at <span className="mono">/mcp</span>. Add it to Claude Code and ask
        about the board in plain words. Claude reads the same alerts and projections as this map.
      </p>
      <div className="cmd mono">
        <code>{cmd}</code>
        <button
          onClick={() => {
            void navigator.clipboard.writeText(cmd);
            setCopied(true);
            window.setTimeout(() => setCopied(false), 1500);
          }}
        >
          {copied ? "copied" : "copy"}
        </button>
      </div>
      <h4>Try</h4>
      <ul className="prompts small">
        <li>"Which flights reach severe turbulence in the next 15 minutes, and what's nearby at lower levels?"</li>
        <li>"Brief me on the worst alert: what does the data show, and how old is it?"</li>
        <li>"We're dispatching DEN to ORD at FL360 in 40 minutes. Is there a better level?"</li>
        <li>"Write a shift handover: open warnings, feed health, anything unacknowledged."</li>
      </ul>
      <h4>Tools</h4>
      <ul className="tools mono small">
        <li>ops_overview</li>
        <li>list_alerts</li>
        <li>flight_brief</li>
        <li>hazards_near</li>
        <li>airport_conditions</li>
        <li>advise_route</li>
        {!readOnly && <li>acknowledge_alert</li>}
      </ul>
      {readOnly && (
        <p className="dim small">
          This public server is read-only, so acknowledge_alert is switched off. Run your own server to try it.
        </p>
      )}
    </section>
  );
}

export function Legend() {
  const sw = (color: string, label: string, hatch = true) => (
    <li>
      <i className={hatch ? "sw hatch" : "sw"} style={{ color, borderColor: color }} />
      {label}
    </li>
  );
  return (
    <aside className="legend">
      <ul>
        {sw(C.convective, "Convective SIGMET")}
        {sw(C.turbulence, "Turbulence")}
        {sw(C.icing, "Icing")}
        {sw(C.ifr, "IFR / mtn obscuration")}
        <li>
          <i className="sym turb">^</i>PIREP turbulence
        </li>
        <li>
          <i className="sym ice">○</i>PIREP icing
        </li>
      </ul>
      <div className="titleblock mono">
        LAMBERT CONFORMAL CONIC · STD PARALLELS 33° 45°
      </div>
    </aside>
  );
}
