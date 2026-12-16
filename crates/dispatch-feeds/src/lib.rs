//! Live feed clients for Project Dispatch.
//!
//! Parsing is separate from fetching: every parser takes bytes, so the same
//! code reads live responses, recorded fixtures and replay files.

pub mod adsb;
pub mod awc;
pub mod fetch;
pub mod lenient;
pub mod resilience;
pub mod sources;

/// Records that parsed, plus a count of the ones that didn't.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Parsed<T> {
    pub items: Vec<T>,
    pub skipped: usize,
}

impl<T> Parsed<T> {
    pub fn with_capacity(n: usize) -> Self {
        Self {
            items: Vec::with_capacity(n),
            skipped: 0,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unexpected shape: {0}")]
    Shape(&'static str),
}
