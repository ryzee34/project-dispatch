//! Project Dispatch server: ingest, alert engine loop, WebSocket fan-out,
//! REST API and MCP tools. `dispatchd` (src/main.rs) is the CLI around it.

pub mod api;
pub mod bench;
pub mod export;
pub mod frame;
pub mod ingest;
pub mod mcp;
pub mod ops;
pub mod pipeline;
pub mod replay;
pub mod store;
pub mod synth;
pub mod ws;
