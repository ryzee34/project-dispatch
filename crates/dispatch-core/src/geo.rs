//! Spherical geometry in nautical miles and degrees.
//!
//! Distances use the haversine formula on a sphere of radius 3440.065 nm,
//! which is within 0.5% of the WGS-84 ellipsoid: plenty for "is this flight
//! heading into that SIGMET" questions. Polygon containment works in the
//! plane of (lon, lat). Hazard polygons are a few hundred miles across, where
//! that approximation holds; areas that cross the antimeridian are split by
//! the caller (none of the US products do).

use serde::{Deserialize, Serialize};

pub const EARTH_RADIUS_NM: f64 = 3440.065;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LatLon {
    pub lat: f64,
    pub lon: f64,
}

impl LatLon {
    pub const fn new(lat: f64, lon: f64) -> Self {
        Self { lat, lon }
    }

    pub fn is_valid(&self) -> bool {
        self.lat.is_finite()
            && self.lon.is_finite()
            && (-90.0..=90.0).contains(&self.lat)
            && (-180.0..=180.0).contains(&self.lon)
    }
}

/// Great-circle distance in nautical miles.
pub fn distance_nm(a: LatLon, b: LatLon) -> f64 {
    let (la1, la2) = (a.lat.to_radians(), b.lat.to_radians());
    let dlat = la2 - la1;
    let dlon = (b.lon - a.lon).to_radians();
    let h = (dlat / 2.0).sin().powi(2) + la1.cos() * la2.cos() * (dlon / 2.0).sin().powi(2);
    2.0 * EARTH_RADIUS_NM * h.sqrt().min(1.0).asin()
}

/// Initial true bearing from `a` to `b`, 0..360 degrees.
pub fn bearing_deg(a: LatLon, b: LatLon) -> f64 {
    let (la1, la2) = (a.lat.to_radians(), b.lat.to_radians());
    let dlon = (b.lon - a.lon).to_radians();
    let y = dlon.sin() * la2.cos();
    let x = la1.cos() * la2.sin() - la1.sin() * la2.cos() * dlon.cos();
    (y.atan2(x).to_degrees() + 360.0) % 360.0
}

/// The point reached from `from` after `dist_nm` along true course `bearing`.
pub fn destination(from: LatLon, bearing: f64, dist_nm: f64) -> LatLon {
    let d = dist_nm / EARTH_RADIUS_NM;
    let brg = bearing.to_radians();
    let la1 = from.lat.to_radians();
    let lo1 = from.lon.to_radians();
    let la2 = (la1.sin() * d.cos() + la1.cos() * d.sin() * brg.cos()).asin();
    let lo2 = lo1 + (brg.sin() * d.sin() * la1.cos()).atan2(d.cos() - la1.sin() * la2.sin());
    LatLon::new(la2.to_degrees(), normalize_lon(lo2.to_degrees()))
}

/// The point a fraction `f` (0..=1) of the way along the great circle a -> b.
pub fn intermediate(a: LatLon, b: LatLon, f: f64) -> LatLon {
    let d = distance_nm(a, b) / EARTH_RADIUS_NM;
    if d < 1e-12 {
        return a;
    }
    let (la1, lo1) = (a.lat.to_radians(), a.lon.to_radians());
    let (la2, lo2) = (b.lat.to_radians(), b.lon.to_radians());
    let s = d.sin();
    let ka = ((1.0 - f) * d).sin() / s;
    let kb = (f * d).sin() / s;
    let x = ka * la1.cos() * lo1.cos() + kb * la2.cos() * lo2.cos();
    let y = ka * la1.cos() * lo1.sin() + kb * la2.cos() * lo2.sin();
    let z = ka * la1.sin() + kb * la2.sin();
    LatLon::new(z.atan2(x.hypot(y)).to_degrees(), y.atan2(x).to_degrees())
}

pub fn normalize_lon(lon: f64) -> f64 {
    let l = (lon + 540.0) % 360.0 - 180.0;
    if l == -180.0 { 180.0 } else { l }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BBox {
    pub min_lat: f64,
    pub min_lon: f64,
    pub max_lat: f64,
    pub max_lon: f64,
}

impl BBox {
    pub fn of(points: &[LatLon]) -> Option<Self> {
        let first = points.first()?;
        let mut b = BBox {
            min_lat: first.lat,
            min_lon: first.lon,
            max_lat: first.lat,
            max_lon: first.lon,
        };
        for p in &points[1..] {
            b.min_lat = b.min_lat.min(p.lat);
            b.max_lat = b.max_lat.max(p.lat);
            b.min_lon = b.min_lon.min(p.lon);
            b.max_lon = b.max_lon.max(p.lon);
        }
        Some(b)
    }

    pub fn contains(&self, p: LatLon) -> bool {
        p.lat >= self.min_lat
            && p.lat <= self.max_lat
            && p.lon >= self.min_lon
            && p.lon <= self.max_lon
    }

    /// A box that holds every point within `nm` of this one (loosely, by degrees).
    pub fn expanded_nm(&self, nm: f64) -> Self {
        let dlat = nm / 60.0;
        let mid = ((self.min_lat + self.max_lat) / 2.0)
            .to_radians()
            .cos()
            .max(0.05);
        let dlon = nm / (60.0 * mid);
        BBox {
            min_lat: self.min_lat - dlat,
            min_lon: self.min_lon - dlon,
            max_lat: self.max_lat + dlat,
            max_lon: self.max_lon + dlon,
        }
    }
}

/// A simple (non-self-intersecting) area outline. The ring is stored open:
/// the last vertex is not a repeat of the first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Polygon {
    ring: Vec<LatLon>,
    bbox: BBox,
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum PolygonError {
    #[error("a polygon needs at least 3 distinct vertices, got {0}")]
    TooFewVertices(usize),
    #[error("vertex {0} is not a valid coordinate")]
    InvalidVertex(usize),
}

impl Polygon {
    pub fn new(mut ring: Vec<LatLon>) -> Result<Self, PolygonError> {
        if let Some(i) = ring.iter().position(|p| !p.is_valid()) {
            return Err(PolygonError::InvalidVertex(i));
        }
        ring.dedup();
        if ring.len() > 1 && ring.first() == ring.last() {
            ring.pop();
        }
        if ring.len() < 3 {
            return Err(PolygonError::TooFewVertices(ring.len()));
        }
        let bbox = BBox::of(&ring).expect("ring is non-empty");
        Ok(Self { ring, bbox })
    }

    pub fn ring(&self) -> &[LatLon] {
        &self.ring
    }

    pub fn bbox(&self) -> BBox {
        self.bbox
    }

    /// Even-odd ray casting in the (lon, lat) plane.
    pub fn contains(&self, p: LatLon) -> bool {
        if !self.bbox.contains(p) {
            return false;
        }
        let mut inside = false;
        let n = self.ring.len();
        let mut j = n - 1;
        for i in 0..n {
            let (a, b) = (self.ring[i], self.ring[j]);
            if (a.lat > p.lat) != (b.lat > p.lat) {
                let x = (b.lon - a.lon) * (p.lat - a.lat) / (b.lat - a.lat) + a.lon;
                if p.lon < x {
                    inside = !inside;
                }
            }
            j = i;
        }
        inside
    }

    pub fn centroid(&self) -> LatLon {
        let n = self.ring.len() as f64;
        let (lat, lon) = self
            .ring
            .iter()
            .fold((0.0, 0.0), |(la, lo), p| (la + p.lat, lo + p.lon));
        LatLon::new(lat / n, lon / n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAX: LatLon = LatLon::new(33.9425, -118.4081);
    const JFK: LatLon = LatLon::new(40.6398, -73.7789);

    #[test]
    fn lax_to_jfk_is_about_2150_nm() {
        let d = distance_nm(LAX, JFK);
        assert!((d - 2150.0).abs() < 15.0, "{d}");
        let b = bearing_deg(LAX, JFK);
        assert!((b - 65.9).abs() < 1.0, "{b}");
    }

    #[test]
    fn destination_inverts_distance_and_bearing() {
        let p = destination(LAX, 65.9, 500.0);
        assert!((distance_nm(LAX, p) - 500.0).abs() < 0.01);
    }

    #[test]
    fn intermediate_endpoints_and_midpoint() {
        let m = intermediate(LAX, JFK, 0.5);
        let d1 = distance_nm(LAX, m);
        let d2 = distance_nm(m, JFK);
        assert!((d1 - d2).abs() < 0.1);
        let s = intermediate(LAX, JFK, 0.0);
        assert!(distance_nm(s, LAX) < 1e-6);
    }

    #[test]
    fn polygon_containment() {
        let sq = Polygon::new(vec![
            LatLon::new(30.0, -100.0),
            LatLon::new(30.0, -90.0),
            LatLon::new(40.0, -90.0),
            LatLon::new(40.0, -100.0),
            LatLon::new(30.0, -100.0),
        ])
        .unwrap();
        assert_eq!(sq.ring().len(), 4, "closing vertex is dropped");
        assert!(sq.contains(LatLon::new(35.0, -95.0)));
        assert!(!sq.contains(LatLon::new(41.0, -95.0)));
        assert!(!sq.contains(LatLon::new(35.0, -89.0)));
    }

    #[test]
    fn concave_polygon() {
        // A "U": the notch at the top middle is outside.
        let u = Polygon::new(vec![
            LatLon::new(0.0, 0.0),
            LatLon::new(0.0, 3.0),
            LatLon::new(3.0, 3.0),
            LatLon::new(3.0, 2.0),
            LatLon::new(1.0, 2.0),
            LatLon::new(1.0, 1.0),
            LatLon::new(3.0, 1.0),
            LatLon::new(3.0, 0.0),
        ])
        .unwrap();
        assert!(u.contains(LatLon::new(2.0, 0.5)));
        assert!(!u.contains(LatLon::new(2.0, 1.5)));
        assert!(u.contains(LatLon::new(0.5, 1.5)));
    }

    #[test]
    fn rejects_degenerate_polygons() {
        assert_eq!(
            Polygon::new(vec![LatLon::new(1.0, 1.0), LatLon::new(1.0, 1.0)]),
            Err(PolygonError::TooFewVertices(1))
        );
        assert_eq!(
            Polygon::new(vec![
                LatLon::new(1.0, 1.0),
                LatLon::new(f64::NAN, 1.0),
                LatLon::new(2.0, 2.0)
            ]),
            Err(PolygonError::InvalidVertex(1))
        );
    }
}
