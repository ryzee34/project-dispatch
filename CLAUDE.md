# project dispatch

Rust workspace (`crates/`) plus a React console (`web/`).

- Check Rust changes with `cargo fmt --all`, `cargo clippy --all-targets -- -D warnings`, `cargo test`. Web: `cd web && npm run typecheck && npm test && npm run build`.
- `dispatch-core` stays pure: no IO, no tokio. Parsing and HTTP live in `dispatch-feeds`; the server wires them together.
- Engine changes: run `cargo run --release -- bench` before and after and put the numbers in the PR.
- Parsers must tolerate missing and extra fields: skip a bad record and count it, never fail the whole response.
- Synthetic data (`dispatchd synth`) uses fictional `DSP` callsigns. Don't commit recordings that aren't from the public feeds.
- The MCP server is at `/mcp` (see `.mcp.json`); `.claude/skills/shift-brief` writes a handover from it.
- Commits are authored by the repo owner with no co-author or tool trailers.
