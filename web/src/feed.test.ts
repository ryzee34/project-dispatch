import { describe, expect, it } from "vitest";
import { destination, flightLevel, reckon, rowToFlight, sortAlerts } from "./feed";
import type { ActiveAlert, Row } from "./types";

const row: Row = ["a1b2c3", "DSP12", 39.86, -104.67, 36000, 450, 90, "B738", 0];

describe("rowToFlight", () => {
  it("maps the compact wire row", () => {
    const f = rowToFlight(row, 1000);
    expect(f).toMatchObject({ hex: "a1b2c3", callsign: "DSP12", alt: 36000, gs: 450, trk: 90, type: "B738", at: 1000 });
  });
});

describe("dead reckoning", () => {
  it("moves 450 kt east by 7.5 nm in a minute", () => {
    const f = rowToFlight(row, 0);
    const p = reckon(f, 60_000);
    expect(p.lat).toBeCloseTo(39.86, 1);
    // 7.5 nm at 39.86°N is about 0.163° of longitude.
    expect(p.lon - -104.67).toBeCloseTo(0.163, 2);
  });

  it("holds slow or trackless targets in place", () => {
    const f = rowToFlight(["x", null, 10, 20, 500, 40, 90, null, null], 0);
    expect(reckon(f, 600_000)).toEqual({ lat: 10, lon: 20 });
  });

  it("goes 60 nm north as one degree of latitude", () => {
    const p = destination(40, -100, 0, 60);
    expect(p.lat).toBeCloseTo(41, 2);
    expect(p.lon).toBeCloseTo(-100, 6);
  });
});

describe("flightLevel", () => {
  it("uses flight levels at and above 18,000 ft", () => {
    expect(flightLevel(36000)).toBe("FL360");
    expect(flightLevel(18000)).toBe("FL180");
    expect(flightLevel(9500)).toBe("9,500 ft");
    expect(flightLevel(null)).toBe("—");
  });
});

describe("sortAlerts", () => {
  const a = (id: string, level: ActiveAlert["level"], eta: number) => ({ id, level, eta_min: eta }) as ActiveAlert;
  it("puts warnings first, then the soonest", () => {
    const sorted = sortAlerts([a("c", "caution", 1), a("w2", "warning", 9), a("w1", "warning", 2), a("v", "advisory", 0)]);
    expect(sorted.map((x) => x.id)).toEqual(["w1", "w2", "c", "v"]);
  });
});
