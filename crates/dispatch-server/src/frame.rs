//! Frames: the unit of data moving from sources into the store.
//!
//! Live pollers and the replay reader both produce frames, so everything
//! downstream (store, engine, WebSocket fan-out) runs the same code whether
//! the data came off the wire a millisecond ago or out of a recording.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use dispatch_core::{Aircraft, Hazard, Metar, Pirep, Timestamp};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
pub enum Frame {
    /// Every aircraft one provider reported inside one watch area.
    Traffic {
        t: Timestamp,
        area: String,
        provider: String,
        fallback: bool,
        aircraft: Vec<Aircraft>,
    },
    /// The complete current set from one area-product feed ("airsigmet", "gairmet").
    Hazards {
        t: Timestamp,
        feed: String,
        hazards: Vec<Hazard>,
    },
    Pireps {
        t: Timestamp,
        pireps: Vec<Pirep>,
    },
    Metars {
        t: Timestamp,
        metars: Vec<Metar>,
    },
}

impl Frame {
    pub fn t(&self) -> Timestamp {
        match self {
            Self::Traffic { t, .. }
            | Self::Hazards { t, .. }
            | Self::Pireps { t, .. }
            | Self::Metars { t, .. } => *t,
        }
    }
}

/// A frame plus when it reached the process, for latency accounting.
#[derive(Debug)]
pub struct Arrived {
    pub frame: Frame,
    pub at: std::time::Instant,
}

impl Arrived {
    pub fn now(frame: Frame) -> Self {
        Self {
            frame,
            at: std::time::Instant::now(),
        }
    }
}

/// Writes frames as gzipped newline-delimited JSON.
pub struct Recorder {
    out: GzEncoder<std::fs::File>,
    pub frames: usize,
}

impl Recorder {
    pub fn create(path: &Path) -> std::io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        Ok(Self {
            out: GzEncoder::new(std::fs::File::create(path)?, Compression::default()),
            frames: 0,
        })
    }

    pub fn write(&mut self, f: &Frame) -> std::io::Result<()> {
        serde_json::to_writer(&mut self.out, f)?;
        self.out.write_all(b"\n")?;
        self.frames += 1;
        Ok(())
    }

    pub fn finish(self) -> std::io::Result<()> {
        self.out.finish()?.sync_all()
    }
}

/// Reads a recording (gzipped or plain NDJSON), sorted by time.
pub fn read_recording(path: &Path) -> anyhow::Result<Vec<Frame>> {
    let file = std::fs::File::open(path)?;
    let reader: Box<dyn BufRead> = if path.extension().is_some_and(|e| e == "gz") {
        Box::new(BufReader::new(GzDecoder::new(file)))
    } else {
        Box::new(BufReader::new(file))
    };
    let mut frames = Vec::new();
    for (i, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        frames.push(
            serde_json::from_str(&line)
                .map_err(|e| anyhow::anyhow!("{}:{}: {e}", path.display(), i + 1))?,
        );
    }
    frames.sort_by_key(Frame::t);
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_gzip() {
        let dir = std::env::temp_dir().join(format!("dispatch-frame-{}", std::process::id()));
        let path = dir.join("r.ndjson.gz");
        let mut rec = Recorder::create(&path).unwrap();
        rec.write(&Frame::Pireps {
            t: 20,
            pireps: vec![],
        })
        .unwrap();
        rec.write(&Frame::Metars {
            t: 10,
            metars: vec![],
        })
        .unwrap();
        rec.finish().unwrap();
        let frames = read_recording(&path).unwrap();
        assert_eq!(
            frames.iter().map(Frame::t).collect::<Vec<_>>(),
            [10, 20],
            "sorted by time"
        );
        std::fs::remove_dir_all(dir).ok();
    }
}
