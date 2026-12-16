// "Sectional chart" palette: chart paper, pale water, ink, and the magenta
// that FAA sectionals use for airways and Class E. Hazard colors follow the
// AWC conventions loosely: red storms, amber turbulence, teal ice.

import type { HazardKind, Level } from "./types";

export const C = {
  paper: "#efe9d6",
  land: "#e7e0c5",
  water: "#cfe1df",
  shore: "#7f9c97",
  border: "#8d8672",
  grid: "rgba(46, 52, 48, 0.28)",
  ink: "#1e1d1a",
  inkSoft: "#4d4a42",
  inkFaint: "rgba(30, 29, 26, 0.35)",
  traffic: "#2c2b27",
  magenta: "#a3195b",
  warning: "#b8321c",
  caution: "#c87612",
  advisory: "#6c6757",
  turbulence: "#c87612",
  icing: "#2f8790",
  convective: "#b8321c",
  ash: "#5e4b3c",
  ifr: "#5a5e70",
};

export function hazardColor(k: HazardKind): string {
  switch (k) {
    case "convective":
      return C.convective;
    case "turbulence":
    case "wind_shear":
      return C.turbulence;
    case "icing":
      return C.icing;
    case "ash":
      return C.ash;
    default:
      return C.ifr;
  }
}

export function levelColor(l: Level): string {
  return l === "warning" ? C.warning : l === "caution" ? C.caution : C.advisory;
}
