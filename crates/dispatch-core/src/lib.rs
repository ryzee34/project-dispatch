//! Domain model and decision logic for Project Dispatch.
//!
//! Everything here is synchronous and free of I/O, so the alert engine and
//! route scoring can be tested and benchmarked without a network.

pub mod alerts;
pub mod engine;
pub mod geo;
pub mod model;
pub mod route;

pub use alerts::{ActiveAlert, AlertBook, AlertEvent};
pub use engine::{Alert, AlertLevel, EngineConfig, HazardIndex};
pub use geo::LatLon;
pub use model::*;
