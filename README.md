# project dispatch

a real-time flight ops board in rust. it pulls live ads-b traffic and aviation weather for the contiguous US, projects every airborne flight 30 minutes ahead, and raises alerts when a flight is heading into a SIGMET, a G-AIRMET or a cluster of pilot reports. alerts stream over a websocket to a map console, and the same picture is served over MCP so claude code can work the board like a dispatcher's copilot.

![the console](docs/console.png)

![a selected flight with its projected path into severe turbulence](docs/flight.png)

> decision support demo on public data. not for operational use.

## what it does

- **ingests** ads-b positions from [adsb.lol](https://adsb.lol), failing over to [airplanes.live](https://airplanes.live) and then OpenSky, plus SIGMETs, convective SIGMETs, G-AIRMETs, PIREPs and METARs from [aviationweather.gov](https://aviationweather.gov/data/api/).
- **projects** each flight along its track for 30 minutes at 1-minute steps. climbs and descents level off at the autopilot's selected altitude when the transponder reports it.
- **alerts** when a projected point lands inside a hazard that is valid at that time and covers that altitude, when moderate-or-worse PIREPs from the last 90 minutes sit within 30 nm and 4,000 ft of the path, or when a flight squawks 7500/7600/7700. alerts are advisory, caution or warning by severity and time to entry, with hysteresis so they don't flap.
- **advises** on routes: `DEN → ORD at FL360` gets scored against the hazards in force, alongside ±2000/±4000 ft and doglegs up to 160 nm either side, weighing hazard minutes against extra fuel.
- **streams** everything over one websocket: a keyframe on connect, then deltas.

## latency

`dispatchd bench` on 4 cores (release build). CI runs the same bench on every push and writes it to the job summary.

**engine pass under stress.** dense synthetic weather: 400 large hazard areas and 600 PIREPs, about two alerts per flight, far more than a real day.

| flights | alerts | p50 ms | p99 ms | flights/s |
|---:|---:|---:|---:|---:|
| 1,000 | 1,913 | 5.2 | 8.5 | 194k |
| 5,000 | 9,596 | 26.1 | 35.7 | 192k |
| 10,000 | 19,152 | 51.0 | 53.7 | 196k |
| 25,000 | 47,832 | 128.1 | 136.4 | 195k |

**frame to socket.** the real server: 5,000 flights arriving as 16 area frames per round (one every 250 ms), 150 hazard areas, 400 PIREPs, about 2,000 live alerts, 100 websocket clients on loopback.

| stage | p50 ms | p99 ms |
|---|---:|---:|
| full engine pass (every flight) | 15.2 | 16.4 |
| incremental pass (only flights a frame moved) | 6.9 | 9.7 |
| frame arrives → update published | 33.6 | 36.4 |
| published → received, per client | 1.9 | 6.5 |

"frame arrives → published" includes a deliberate 25 ms debounce that batches bursts of frames into one engine pass. the median traffic message is 19 KB because clients get deltas, not the whole picture.

## how it's built

```
  adsb.lol → airplanes.live → opensky        aviationweather.gov
  (failover)                                 sigmet · g-airmet · pirep · metar
            │                                          │
            └──── pollers: retry, breaker, rate limit ─┘
                              │
                  bounded mpsc(64): backpressure ──▶ recorder (optional)
                              │
                           applier
                              │
              store: flights, hazard R-trees, alert book
              engine: incremental pass on new data, full pass every tick
                              │
                       broadcast(256)
                              │
        ┌─────────────────────┼──────────────────────┐
   REST /api/*         WS /ws: keyframe + deltas    MCP /mcp: claude code
```

three crates:

- `dispatch-core`: pure domain code, no io. geometry (great circle, point in polygon), the projection and hazard engine (R-tree indexes, rayon across flights), the alert book and the route advisor. 701 airports with scheduled service are compiled in.
- `dispatch-feeds`: tolerant parsers for readsb, OpenSky and AWC json, and the resilience pieces: full-jitter exponential backoff, a circuit breaker (closed / open / half-open with a doubling cooldown), a token bucket per host, and provider failover.
- `dispatch-server`: the `dispatchd` binary. tokio pipeline, axum REST + websocket, the rmcp MCP server, prometheus metrics, record / replay / export / bench / synth subcommands.

the console in `web/` is react 19 with a canvas map on a lambert conformal conic projection (standard parallels 33° and 45°, like FAA sectional charts), drawn with d3-geo. it dead-reckons planes between updates so they move smoothly, and it falls back to a baked recording when the server is asleep.

## reliability

- **backpressure, not buffering.** pollers feed a bounded channel; a slow engine slows polling instead of growing memory.
- **slow clients don't slow anyone else.** each websocket send has a 5 s timeout. a client that lags the broadcast gets a resync (fresh keyframe) and one that times out is dropped. there's a connection cap that answers 503.
- **every feed degrades on its own.** each upstream has its own breaker and rate limit. a 200 with an unparseable body counts as a failure. `/api/health` and the console's feed lights show ok / degraded / down from each feed's age and failure streak, and `/readyz` turns ready only once traffic and SIGMETs have both landed once.
- **alerts are stable.** an alert clears only after 3 missed cycles, ETA jitter under 3 min doesn't count as an update, and an acknowledged alert reopens if it escalates.
- **copy on write.** flights and alerts are shared as `Arc`s and the published view is swapped atomically (`arc-swap`), so readers never block the engine.
- **safe to leave public.** there are no keys or personal data, only public feeds. the public deploy runs with `READ_ONLY=true`, so acknowledging alerts is refused over REST and the MCP ack tool isn't offered, and route scoring (the one CPU-heavy request) is capped at 2 at a time, turning extras away with a 503.
- **tested end to end.** unit tests in each crate, parser tests against real responses captured from every feed (`fixtures/raw`), wiremock tests for retries and breakers, and e2e tests that boot the server on synthetic data and check REST, the websocket message order, deltas, acks, the client cap and the MCP tools through a real MCP client.

## claude as copilot

the server speaks MCP over streamable HTTP at `/mcp`. point claude code at it:

```sh
claude mcp add --transport http dispatch http://127.0.0.1:8080/mcp
```

(this repo's `.mcp.json` already does that for a local server.) tools:

| tool | what it answers |
|---|---|
| `ops_overview` | counts, feed health, latency, worst alerts |
| `list_alerts` | alerts filtered by level and kind |
| `flight_brief` | one flight: position, projection, alerts, nearby PIREPs |
| `hazards_near` | hazards and PIREPs around an airport or point |
| `airport_conditions` | latest METAR and flight category |
| `advise_route` | score a route and its alternatives |
| `acknowledge_alert` | ack an alert as claude, with a note |

try "which flights reach severe turbulence in the next 15 minutes, and what's nearby at lower levels?" or run the `/shift-brief` skill in `.claude/skills` for a handover note.

## run it

```sh
# synthetic data, no network needed
cargo run --release -- synth --out /tmp/synth.ndjson.gz
cargo run --release -- serve --replay /tmp/synth.ndjson.gz

# live feeds
cargo run --release -- serve

# console (proxies /api, /ws and /mcp to :8080)
cd web && npm install && npm run dev
```

other subcommands: `record` (poll the live feeds into a recording), `export` (bake a recording into the console's offline replay), `bench`.

## deploy

everything runs on free tiers:

- **server**: `render.yaml` is a render blueprint for a free docker web service. free instances sleep after 15 idle minutes and take about a minute to wake, which is why the console has an offline mode.
- **console**: the `Pages` workflow builds `web/` to github pages. set the repo variable `DISPATCH_API_URL` to the render url to make it live.
- **data**: the `Record live data` workflow polls the real feeds from an actions runner for 10 minutes, keeps the raw responses, and bakes the replay the console plays offline. it pushes to a `live-data` branch so a new recording lands by pull request. the bundled replay is real traffic and weather from 2026-12-16 around 07Z.

## data and limits

ads-b coverage is crowd-fed and patchy outside metro areas. adsb.lol data is ODbL; airplanes.live is for non-commercial use. aviationweather.gov products are public domain. the projection is straight dead reckoning, so it doesn't know about flight plans, turns or step climbs, and hazard polygons are only as good as their forecasts. this is a portfolio project, not a dispatch system.
