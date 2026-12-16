//! The domain model every feed normalizes into.

use serde::{Deserialize, Serialize};

use crate::geo::{LatLon, Polygon};

/// Unix time in seconds.
pub type Timestamp = i64;

/// One aircraft's latest ADS-B state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Aircraft {
    /// 24-bit ICAO address in lowercase hex: the stable identity of an airframe.
    pub hex: String,
    pub callsign: Option<String>,
    pub registration: Option<String>,
    pub type_code: Option<String>,
    pub pos: LatLon,
    /// Pressure altitude in feet. None when unknown.
    pub alt_ft: Option<i32>,
    pub on_ground: bool,
    pub gs_kt: Option<f64>,
    pub track_deg: Option<f64>,
    pub vrate_fpm: Option<f64>,
    /// The altitude dialed into the autopilot (MCP/FCU), when broadcast.
    /// Lets the engine level a climb off where the crew will, not at a guess.
    #[serde(default)]
    pub selected_alt_ft: Option<i32>,
    pub squawk: Option<String>,
    /// When the position was measured.
    pub seen_at: Timestamp,
    /// Which provider reported it.
    pub source: String,
}

impl Aircraft {
    pub fn label(&self) -> &str {
        self.callsign.as_deref().unwrap_or(&self.hex)
    }

    /// Squawks that mean the crew declared an emergency.
    pub fn emergency_squawk(&self) -> Option<&'static str> {
        match self.squawk.as_deref() {
            Some("7500") => Some("hijack"),
            Some("7600") => Some("radio failure"),
            Some("7700") => Some("general emergency"),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HazardKind {
    Convective,
    Turbulence,
    Icing,
    Ifr,
    MountainObscuration,
    Ash,
    WindShear,
    SurfaceWind,
    Other,
}

impl HazardKind {
    /// Does this hazard matter to an aircraft at cruise and climb altitudes?
    /// IFR and mountain obscuration are about ceilings and visibility: they
    /// change where you can land, not the ride, so the en-route engine skips them.
    pub fn affects_enroute(self) -> bool {
        matches!(
            self,
            Self::Convective | Self::Turbulence | Self::Icing | Self::Ash | Self::WindShear
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Convective => "convective",
            Self::Turbulence => "turbulence",
            Self::Icing => "icing",
            Self::Ifr => "ifr",
            Self::MountainObscuration => "mountain_obscuration",
            Self::Ash => "ash",
            Self::WindShear => "wind_shear",
            Self::SurfaceWind => "surface_wind",
            Self::Other => "other",
        }
    }

    /// Words for summaries: "severe convective", "moderate wind shear".
    pub fn words(self) -> &'static str {
        match self {
            Self::Ifr => "IFR",
            Self::MountainObscuration => "mountain obscuration",
            Self::WindShear => "wind shear",
            Self::SurfaceWind => "surface wind",
            k => k.as_str(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Light = 1,
    Moderate = 2,
    Severe = 3,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Moderate => "moderate",
            Self::Severe => "severe",
        }
    }

    /// Parses the intensity words used by PIREPs and SIGMETs: LGT, LGT-MOD,
    /// MOD, MOD-SEV, SEV, EXTRM. A range rounds up, since dispatch plans for
    /// the worse end. NEG, SMTH, NONE and blanks are "no hazard".
    pub fn parse_intensity(raw: &str) -> Option<Self> {
        let s = raw.trim().to_ascii_uppercase();
        let s = s.as_str();
        if s.is_empty() || s.starts_with("NEG") || s == "NONE" || s == "SMTH" || s == "SMOOTH" {
            return None;
        }
        let words: Vec<&str> = s.split(['-', ' ', '/']).filter(|w| !w.is_empty()).collect();
        let rank = |w: &str| match w {
            "LGT" | "LIGHT" | "LT" | "TRACE" | "TRC" | "SMTH" => 1,
            "MOD" | "MODERATE" => 2,
            "SEV" | "SEVERE" | "HVY" | "EXTRM" | "EXTREME" => 3,
            _ => 0,
        };
        match words.iter().map(|w| rank(w)).max().unwrap_or(0) {
            1 => Some(Self::Light),
            2 => Some(Self::Moderate),
            3 => Some(Self::Severe),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HazardSource {
    Sigmet,
    ConvectiveSigmet,
    Airmet,
    GAirmet,
    InternationalSigmet,
    Cwa,
}

/// An area weather product: SIGMET, convective SIGMET, AIRMET or G-AIRMET.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hazard {
    /// Stable across polls of the same product, so alerts don't churn.
    pub id: String,
    pub source: HazardSource,
    pub kind: HazardKind,
    pub severity: Severity,
    /// Feet MSL. 0 means the surface.
    pub floor_ft: i32,
    pub ceiling_ft: i32,
    pub area: Polygon,
    pub valid_from: Timestamp,
    pub valid_to: Timestamp,
    /// A short human label like "SIGMET NOVEMBER 3" or "G-AIRMET TURB-HI".
    pub label: String,
    pub raw: Option<String>,
}

impl Hazard {
    pub fn active_at(&self, t: Timestamp) -> bool {
        t >= self.valid_from && t <= self.valid_to
    }

    pub fn covers_altitude(&self, alt_ft: i32) -> bool {
        alt_ft >= self.floor_ft && alt_ft <= self.ceiling_ft
    }
}

/// A pilot report: the ground truth for turbulence and icing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pirep {
    pub id: String,
    pub pos: LatLon,
    pub alt_ft: Option<i32>,
    pub obs_time: Timestamp,
    pub aircraft_type: Option<String>,
    pub turbulence: Option<Severity>,
    pub icing: Option<Severity>,
    pub urgent: bool,
    pub raw: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum FlightCategory {
    #[serde(rename = "VFR")]
    Vfr,
    #[serde(rename = "MVFR")]
    Mvfr,
    #[serde(rename = "IFR")]
    Ifr,
    #[serde(rename = "LIFR")]
    Lifr,
}

/// A surface observation at an airport.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Metar {
    pub station: String,
    pub name: Option<String>,
    pub pos: LatLon,
    pub obs_time: Timestamp,
    pub flight_category: Option<FlightCategory>,
    pub wind_dir_deg: Option<i32>,
    pub wind_kt: Option<i32>,
    pub gust_kt: Option<i32>,
    pub visibility_sm: Option<f64>,
    pub ceiling_ft: Option<i32>,
    pub wx: Option<String>,
    pub raw: String,
}
