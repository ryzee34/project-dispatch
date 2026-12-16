// Builds src/geo/basemap.json: North American land outlines (countries-50m)
// and US state borders (states-10m), trimmed to the chart's area and
// rounded to 0.01 degree (~1 km). Run with `node scripts/basemap.mjs`.
import { readFileSync, writeFileSync } from "node:fs";
import { feature, mesh } from "topojson-client";

const BOX = { w: -135, e: -52, s: 14, n: 58 };
const round = (x) => Math.round(x * 100) / 100;
const inBox = ([lon, lat]) => lon >= BOX.w - 8 && lon <= BOX.e + 8 && lat >= BOX.s - 8 && lat <= BOX.n + 8;

function rings(geom) {
  if (geom.type === "Polygon") return geom.coordinates;
  if (geom.type === "MultiPolygon") return geom.coordinates.flat();
  return [];
}

function simplify(ring) {
  const out = [];
  for (const p of ring) {
    const q = [round(p[0]), round(p[1])];
    const last = out[out.length - 1];
    if (!last || last[0] !== q[0] || last[1] !== q[1]) out.push(q);
  }
  return out;
}

const world = JSON.parse(readFileSync("node_modules/world-atlas/countries-50m.json", "utf8"));
const land = [];
for (const f of feature(world, world.objects.countries).features) {
  for (const r of rings(f.geometry)) {
    if (r.some(inBox) && r.length > 3) land.push(simplify(r));
  }
}

const us = JSON.parse(readFileSync("node_modules/us-atlas/states-10m.json", "utf8"));
const borders = mesh(us, us.objects.states, (a, b) => a !== b).coordinates.map(simplify);
const nation = mesh(us, us.objects.nation).coordinates.map(simplify);

// Lakes Superior..Ontario are part of the land polygons' holes in 50m data; keep holes.
writeFileSync("src/geo/basemap.json", JSON.stringify({ land, states: borders, coast: nation }));
console.log(`land rings ${land.length}, state borders ${borders.length}, coast lines ${nation.length}`);
