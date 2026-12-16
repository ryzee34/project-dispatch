import { useEffect, useMemo, useState, useSyncExternalStore } from "react";
import { Chart } from "./Chart";
import { API_BASE, Feed, LIVE_ENABLED, reckon } from "./feed";
import { AlertBoard, Copilot, FlightCard, Legend, RouteCheck, TopBar } from "./panels";
import type { RouteReport } from "./types";

type Tab = "alerts" | "route" | "copilot";

export function App() {
  const feed = useMemo(() => new Feed(LIVE_ENABLED, API_BASE), []);
  useEffect(() => feed.start(), [feed]);
  const state = useSyncExternalStore(feed.subscribe, feed.getSnapshot);
  const [selected, setSelected] = useState<string | null>(null);
  const [focus, setFocus] = useState<{ lat: number; lon: number; n: number } | null>(null);
  const [tab, setTab] = useState<Tab>("alerts");
  const [route, setRoute] = useState<RouteReport | null>(null);

  return (
    <div className="app">
      <TopBar feed={feed} state={state} />
      <main>
        <div className="map-col">
          <Chart feed={feed} state={state} selected={selected} onSelect={setSelected} route={tab === "route" ? route : null} focus={focus} />
          <Legend />
          {state.liveError && state.source.kind !== "recorded" && <div className="banner">{state.liveError}</div>}
        </div>
        <aside className="side">
          {selected && <FlightCard state={state} hex={selected} onClose={() => setSelected(null)} />}
          <nav className="tabs">
            {(["alerts", "route", "copilot"] as Tab[]).map((t) => (
              <button key={t} className={tab === t ? "on" : ""} onClick={() => setTab(t)}>
                {t === "alerts" ? `Alerts ${state.alerts.length}` : t === "route" ? "Route" : "Copilot"}
              </button>
            ))}
          </nav>
          <div className="tab-body">
            {tab === "alerts" && (
              <AlertBoard
                feed={feed}
                state={state}
                selected={selected}
                onPick={(a) => {
                  setSelected(a.hex);
                  const f = state.flights.get(a.hex);
                  const p = f ? reckon(f, Date.now()) : a.entry;
                  setFocus({ lat: p.lat, lon: p.lon, n: Date.now() });
                }}
              />
            )}
            {tab === "route" && <RouteCheck state={state} onRoute={setRoute} />}
            {tab === "copilot" && <Copilot readOnly={state.readOnly} />}
          </div>
          <footer className="foot small dim">
            Decision support demo on public data (adsb.lol, airplanes.live, aviationweather.gov). Not for operational use.{" "}
            <a href="https://github.com/ryzee34/project-dispatch">Source</a>
          </footer>
        </aside>
      </main>
    </div>
  );
}
