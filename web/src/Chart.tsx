// The chart: a Lambert conformal conic map (the projection of FAA sectional
// charts, standard parallels 33° and 45°) drawn on canvas. The basemap is
// projected once into Path2D objects; pan and zoom are a canvas transform,
// so a drag only re-strokes cached paths.

import { useEffect, useMemo, useRef, useState } from "react";
import { geoConicConformal, geoPath, type GeoProjection } from "d3-geo";
import { select } from "d3-selection";
import "d3-transition";
import { zoom, zoomIdentity, type ZoomTransform } from "d3-zoom";
import basemap from "./geo/basemap.json";
import type { Feed, State } from "./feed";
import { flightLevel, reckon } from "./feed";
import type { ActiveAlert, Flight, Hazard, HazardKind, RouteReport } from "./types";
import { C, hazardColor, levelColor } from "./theme";

type Props = {
  feed: Feed;
  state: State;
  selected: string | null;
  onSelect: (hex: string | null) => void;
  route: RouteReport | null;
  focus: { lat: number; lon: number; n: number } | null;
};

type Hover =
  | { kind: "flight"; x: number; y: number; f: Flight; alert: ActiveAlert | undefined }
  | { kind: "hazard"; x: number; y: number; h: Hazard }
  | null;

const CONUS: GeoJSON.Feature = {
  type: "Feature",
  properties: {},
  // Points on the actual outline: lat/lon box corners project far outside
  // the country on a conic, which would waste a third of the screen.
  geometry: {
    type: "MultiPoint",
    coordinates: [[-124.7, 48.4], [-124.2, 40.4], [-117.1, 32.5], [-97.2, 25.9], [-81.0, 24.5], [-80.0, 26.5], [-67.0, 44.8], [-95.2, 49.4], [-122.8, 49.0]],
  },
};

function makeProjection(w: number, h: number): GeoProjection {
  return geoConicConformal().parallels([33, 45]).rotate([96, 0]).center([0, 38]).fitExtent([[24, 24], [w - 24, h - 24]], CONUS);
}

function pathOf(proj: GeoProjection, coords: number[][][], closed: boolean): Path2D {
  const p = new Path2D();
  const gen = geoPath(proj, p as unknown as CanvasRenderingContext2D);
  for (const c of coords) gen(closed ? { type: "Polygon", coordinates: [c] } : { type: "LineString", coordinates: c });
  return p;
}

const hatches = new Map<string, CanvasPattern | null>();

function hatch(color: string, dense: boolean): CanvasPattern | null {
  const key = `${color}${dense}`;
  if (!hatches.has(key)) hatches.set(key, makeHatch(color, dense));
  return hatches.get(key)!;
}

function makeHatch(color: string, dense: boolean): CanvasPattern | null {
  const s = dense ? 7 : 10;
  const c = document.createElement("canvas");
  c.width = c.height = s;
  const g = c.getContext("2d")!;
  g.strokeStyle = color;
  g.lineWidth = 1.1;
  g.beginPath();
  g.moveTo(0, s);
  g.lineTo(s, 0);
  g.moveTo(-1, 1);
  g.lineTo(1, -1);
  g.moveTo(s - 1, s + 1);
  g.lineTo(s + 1, s - 1);
  g.stroke();
  return g.createPattern(c, "repeat");
}

const PLANE = (() => {
  // A small airliner silhouette pointing up, ~12 px long.
  const p = new Path2D();
  p.moveTo(0, -6);
  p.lineTo(1.1, -2.5);
  p.lineTo(5.5, 0.6);
  p.lineTo(5.5, 1.8);
  p.lineTo(1.1, 0.6);
  p.lineTo(0.9, 3.8);
  p.lineTo(2.4, 5.2);
  p.lineTo(2.4, 6);
  p.lineTo(0, 5.3);
  p.lineTo(-2.4, 6);
  p.lineTo(-2.4, 5.2);
  p.lineTo(-0.9, 3.8);
  p.lineTo(-1.1, 0.6);
  p.lineTo(-5.5, 1.8);
  p.lineTo(-5.5, 0.6);
  p.lineTo(-1.1, -2.5);
  p.closePath();
  return p;
})();

export function Chart({ feed, state, selected, onSelect, route, focus }: Props) {
  const wrap = useRef<HTMLDivElement>(null);
  const canvas = useRef<HTMLCanvasElement>(null);
  const [size, setSize] = useState({ w: 800, h: 600 });
  const [transform, setTransform] = useState<ZoomTransform>(zoomIdentity);
  const [hover, setHover] = useState<Hover>(null);
  const [tick, setTick] = useState(0);
  const screen = useRef<{ x: number; y: number; f: Flight }[]>([]);
  const zoomRef = useRef<ReturnType<typeof zoom<HTMLCanvasElement, unknown>> | null>(null);

  // Size to the container.
  useEffect(() => {
    const el = wrap.current!;
    const ro = new ResizeObserver(([e]) => setSize({ w: Math.max(200, e.contentRect.width), h: Math.max(200, e.contentRect.height) }));
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  // Positions are dead-reckoned between updates: redraw once a second.
  useEffect(() => {
    const id = window.setInterval(() => setTick((t) => t + 1), 1000);
    return () => window.clearInterval(id);
  }, []);

  const proj = useMemo(() => makeProjection(size.w, size.h), [size.w, size.h]);

  const base = useMemo(() => {
    const b = basemap as { land: number[][][]; states: number[][][]; coast: number[][][] };
    return {
      land: pathOf(proj, b.land, true),
      states: pathOf(proj, b.states, false),
      coast: pathOf(proj, b.coast, false),
      grid: (() => {
        const lines: number[][][] = [];
        for (let lon = -130; lon <= -60; lon += 5) lines.push(Array.from({ length: 41 }, (_, i) => [lon, 15 + i]));
        for (let lat = 20; lat <= 55; lat += 5) lines.push(Array.from({ length: 81 }, (_, i) => [-135 + i, lat]));
        return pathOf(proj, lines, false);
      })(),
      ticks: (() => {
        // Sectional-style ticks: every degree along the 5° lines.
        const t: number[][][] = [];
        for (let lon = -130; lon <= -60; lon += 5)
          for (let lat = 15; lat <= 55; lat += 1) t.push([[lon - 0.18, lat], [lon + 0.18, lat]]);
        for (let lat = 20; lat <= 55; lat += 5)
          for (let lon = -135; lon <= -55; lon += 1) t.push([[lon, lat - 0.12], [lon, lat + 0.12]]);
        return pathOf(proj, t, false);
      })(),
    };
  }, [proj]);

  const hazardPaths = useMemo(
    () => state.hazards.map((h) => ({ h, path: pathOf(proj, [[...h.area.ring.map((p) => [p.lon, p.lat]), [h.area.ring[0].lon, h.area.ring[0].lat]]], true) })),
    [state.hazards, proj],
  );

  // d3-zoom drives the transform.
  useEffect(() => {
    const el = canvas.current!;
    const z = zoom<HTMLCanvasElement, unknown>()
      .scaleExtent([0.8, 40])
      .on("zoom", (e) => setTransform(e.transform));
    zoomRef.current = z;
    select(el).call(z).on("dblclick.zoom", null);
    return () => {
      select(el).on(".zoom", null);
    };
  }, []);

  // Fly to a point (an alert row was clicked).
  useEffect(() => {
    if (!focus || !zoomRef.current || !canvas.current) return;
    const p = proj([focus.lon, focus.lat]);
    if (!p) return;
    const k = Math.max(transform.k, 3);
    const t = zoomIdentity.translate(size.w / 2 - k * p[0], size.h / 2 - k * p[1]).scale(k);
    select(canvas.current).transition().duration(600).call(zoomRef.current.transform, t);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [focus]);

  const alertByHex = useMemo(() => {
    const m = new Map<string, ActiveAlert>();
    for (const a of state.alerts) if (!m.has(a.hex)) m.set(a.hex, a);
    return m;
  }, [state.alerts]);

  // Draw.
  useEffect(() => {
    const el = canvas.current!;
    const dpr = window.devicePixelRatio || 1;
    if (el.width !== Math.round(size.w * dpr)) el.width = Math.round(size.w * dpr);
    if (el.height !== Math.round(size.h * dpr)) el.height = Math.round(size.h * dpr);
    const g = el.getContext("2d")!;
    const { k, x, y } = transform;
    const nowMs = Date.now();
    const dataNow = feed.now();

    g.setTransform(dpr, 0, 0, dpr, 0, 0);
    g.fillStyle = C.water;
    g.fillRect(0, 0, size.w, size.h);

    g.setTransform(dpr * k, 0, 0, dpr * k, dpr * x, dpr * y);
    g.fillStyle = C.land;
    g.fill(base.land, "evenodd");
    g.lineWidth = 0.8 / k;
    g.strokeStyle = C.shore;
    g.stroke(base.land);
    g.setLineDash([3 / k, 2 / k]);
    g.strokeStyle = C.border;
    g.lineWidth = 0.7 / k;
    g.stroke(base.states);
    g.setLineDash([]);
    g.strokeStyle = C.grid;
    g.lineWidth = 0.6 / k;
    g.stroke(base.grid);
    g.stroke(base.ticks);

    // Hazards: hatched fills, solid outlines, inactive (forecast) ones dashed.
    for (const { h, path } of hazardPaths) {
      const active = dataNow >= h.valid_from && dataNow <= h.valid_to;
      const col = hazardColor(h.kind);
      const pat = hatch(col, h.severity === "severe");
      if (pat && active) {
        pat.setTransform(new DOMMatrix().scale(1 / k));
        g.globalAlpha = h.kind === "ifr" || h.kind === "mountain_obscuration" ? 0.35 : 0.75;
        g.fillStyle = pat;
        g.fill(path);
      }
      g.globalAlpha = active ? 1 : 0.5;
      g.strokeStyle = col;
      g.lineWidth = (h.severity === "severe" ? 2 : 1.3) / k;
      if (!active) g.setLineDash([5 / k, 4 / k]);
      g.stroke(path);
      g.setLineDash([]);
      g.globalAlpha = 1;
    }

    // Everything below is drawn in screen space so symbols keep their size.
    g.setTransform(dpr, 0, 0, dpr, 0, 0);
    const toScreen = (lon: number, lat: number) => {
      const p = proj([lon, lat]);
      return p ? [x + k * p[0], y + k * p[1]] : null;
    };

    // Route options.
    if (route) {
      route.options.forEach((o, i) => {
        const pts = o.path.map(([lat, lon]) => toScreen(lon, lat)).filter(Boolean) as number[][];
        if (pts.length < 2) return;
        g.beginPath();
        pts.forEach(([px, py], j) => (j ? g.lineTo(px, py) : g.moveTo(px, py)));
        if (i === 0) {
          g.strokeStyle = C.magenta;
          g.lineWidth = 3;
        } else if (o.name === "filed") {
          g.strokeStyle = C.ink;
          g.lineWidth = 1.5;
          g.setLineDash([6, 4]);
        } else {
          g.strokeStyle = C.inkFaint;
          g.lineWidth = 1;
        }
        g.stroke();
        g.setLineDash([]);
      });
    }

    // PIREPs: a sectional-flavoured symbol per report.
    for (const p of state.pireps) {
      const s = toScreen(p.pos.lon, p.pos.lat);
      if (!s) continue;
      const worst = p.turbulence === "severe" || p.icing === "severe" ? 2 : p.turbulence === "moderate" || p.icing === "moderate" ? 1 : 0;
      if (worst === 0 && k < 2.5) continue;
      g.strokeStyle = p.icing && !p.turbulence ? C.icing : worst === 2 ? C.warning : C.turbulence;
      g.lineWidth = worst === 2 ? 2 : 1.4;
      g.beginPath();
      // Turbulence: a "^" pair. Icing: a ring.
      if (p.turbulence) {
        g.moveTo(s[0] - 5, s[1] + 3);
        g.lineTo(s[0], s[1] - 3);
        g.lineTo(s[0] + 5, s[1] + 3);
        if (worst === 2) {
          g.moveTo(s[0] - 5, s[1] + 7);
          g.lineTo(s[0], s[1] + 1);
          g.lineTo(s[0] + 5, s[1] + 7);
        }
      } else {
        g.arc(s[0], s[1], 4, 0, Math.PI * 2);
      }
      g.stroke();
    }

    // Traffic.
    const pts: { x: number; y: number; f: Flight }[] = [];
    const sel = selected ? state.flights.get(selected) : undefined;
    const labels = k >= 3.5;
    g.font = `600 10px "B612 Mono", monospace`;
    for (const f of state.flights.values()) {
      const pos = reckon(f, nowMs);
      const s = toScreen(pos.lon, pos.lat);
      if (!s || s[0] < -20 || s[1] < -20 || s[0] > size.w + 20 || s[1] > size.h + 20) continue;
      pts.push({ x: s[0], y: s[1], f });
      const ahead = f.trk != null ? reckon({ ...f, gs: 300, at: nowMs }, nowMs, 1) : null;
      const s2 = ahead ? toScreen(ahead.lon, ahead.lat) : null;
      const ang = s2 ? Math.atan2(s2[0] - s[0], -(s2[1] - s[1])) : 0;
      const a = alertByHex.get(f.hex);
      const isSel = f.hex === selected;
      const scale = isSel ? 1.5 : a ? 1.15 : k > 4 ? 1 : 0.8;
      g.save();
      g.translate(s[0], s[1]);
      g.rotate(ang);
      g.scale(scale, scale);
      g.fillStyle = isSel ? C.magenta : a ? levelColor(a.level) : C.traffic;
      g.globalAlpha = isSel || a ? 1 : 0.72;
      g.fill(PLANE);
      g.restore();
      if ((labels && (a || k >= 7)) || isSel) {
        g.globalAlpha = 1;
        g.fillStyle = C.ink;
        g.fillText(f.callsign ?? f.hex, s[0] + 9, s[1] - 4);
        if (isSel || k >= 7) {
          g.fillStyle = C.inkSoft;
          g.fillText(`${flightLevel(f.alt)} ${f.gs ?? "—"}kt`, s[0] + 9, s[1] + 8);
        }
      }
    }
    g.globalAlpha = 1;
    screen.current = pts;

    // The selected flight's projected path, ticked every 5 minutes.
    if (sel) {
      g.strokeStyle = C.magenta;
      g.fillStyle = C.magenta;
      g.lineWidth = 2;
      g.setLineDash([7, 5]);
      g.beginPath();
      for (let m = 0; m <= state.horizonMin; m += 1) {
        const p = reckon(sel, nowMs, m);
        const s = toScreen(p.lon, p.lat);
        if (!s) continue;
        if (m === 0) g.moveTo(s[0], s[1]);
        else g.lineTo(s[0], s[1]);
      }
      g.stroke();
      g.setLineDash([]);
      g.font = `700 10px "B612 Mono", monospace`;
      for (let m = 5; m <= state.horizonMin; m += 5) {
        const p = reckon(sel, nowMs, m);
        const s = toScreen(p.lon, p.lat);
        if (!s) continue;
        g.beginPath();
        g.arc(s[0], s[1], 3, 0, Math.PI * 2);
        g.fill();
        if (m % 10 === 0) g.fillText(`+${m}`, s[0] + 6, s[1] + 12);
      }
      // Where its alerts begin.
      for (const a of state.alerts.filter((x) => x.hex === sel.hex)) {
        const s = toScreen(a.entry.lon, a.entry.lat);
        if (!s) continue;
        g.strokeStyle = levelColor(a.level);
        g.lineWidth = 2.5;
        g.beginPath();
        g.moveTo(s[0] - 7, s[1] - 7);
        g.lineTo(s[0] + 7, s[1] + 7);
        g.moveTo(s[0] + 7, s[1] - 7);
        g.lineTo(s[0] - 7, s[1] + 7);
        g.stroke();
      }
    }
  }, [size, transform, base, hazardPaths, state, selected, alertByHex, route, proj, feed, tick]);

  const pick = (ev: React.MouseEvent) => {
    const r = canvas.current!.getBoundingClientRect();
    const mx = ev.clientX - r.left;
    const my = ev.clientY - r.top;
    let best: { d: number; f: Flight } | null = null;
    for (const p of screen.current) {
      const d = (p.x - mx) ** 2 + (p.y - my) ** 2;
      if (d < 144 && (!best || d < best.d)) best = { d, f: p.f };
    }
    return { mx, my, flight: best?.f ?? null };
  };

  const hazardAt = (mx: number, my: number): Hazard | null => {
    const g = canvas.current!.getContext("2d")!;
    const { k, x, y } = transform;
    const bx = (mx - x) / k;
    const by = (my - y) / k;
    g.setTransform(1, 0, 0, 1, 0, 0);
    const kinds: HazardKind[] = ["convective", "ash", "turbulence", "icing", "wind_shear", "ifr", "mountain_obscuration"];
    const hits = hazardPaths.filter(({ path }) => g.isPointInPath(path, bx, by)).map((p) => p.h);
    hits.sort((a, b) => kinds.indexOf(a.kind) - kinds.indexOf(b.kind));
    return hits[0] ?? null;
  };

  return (
    <div className="chart" ref={wrap}>
      <canvas
        ref={canvas}
        style={{ width: size.w, height: size.h }}
        onMouseMove={(ev) => {
          const { mx, my, flight } = pick(ev);
          if (flight) setHover({ kind: "flight", x: mx, y: my, f: flight, alert: alertByHex.get(flight.hex) });
          else {
            const h = hazardAt(mx, my);
            setHover(h ? { kind: "hazard", x: mx, y: my, h } : null);
          }
        }}
        onMouseLeave={() => setHover(null)}
        onClick={(ev) => onSelect(pick(ev).flight?.hex ?? null)}
      />
      {hover && (
        <div className="tip" style={{ left: hover.x + 14, top: hover.y + 14 }}>
          {hover.kind === "flight" ? (
            <>
              <b>{hover.f.callsign ?? hover.f.hex}</b> <span className="mono">{hover.f.type ?? ""}</span>
              <div className="mono">
                {flightLevel(hover.f.alt)} · {hover.f.gs ?? "—"} kt · {hover.f.trk ?? "—"}°
              </div>
              {hover.alert && <div className={`tip-alert ${hover.alert.level}`}>{hover.alert.summary}</div>}
            </>
          ) : (
            <>
              <b>{hover.h.label}</b>
              <div className="mono">
                {hover.h.severity} {hover.h.kind.replace("_", " ")} · {hover.h.floor_ft === 0 ? "SFC" : flightLevel(hover.h.floor_ft)}–
                {flightLevel(hover.h.ceiling_ft)}
              </div>
              <div className="mono dim">
                valid {utc(hover.h.valid_from)}–{utc(hover.h.valid_to)}
              </div>
            </>
          )}
        </div>
      )}
      <div className="zoom-buttons">
        <button aria-label="Zoom in" onClick={() => zoomRef.current && select(canvas.current!).transition().call(zoomRef.current.scaleBy, 1.6)}>+</button>
        <button aria-label="Zoom out" onClick={() => zoomRef.current && select(canvas.current!).transition().call(zoomRef.current.scaleBy, 1 / 1.6)}>−</button>
        <button aria-label="Reset view" onClick={() => zoomRef.current && select(canvas.current!).transition().call(zoomRef.current.transform, zoomIdentity)}>⌂</button>
      </div>
    </div>
  );
}

export function utc(t: number): string {
  const d = new Date(t * 1000);
  return `${String(d.getUTCHours()).padStart(2, "0")}${String(d.getUTCMinutes()).padStart(2, "0")}Z`;
}
