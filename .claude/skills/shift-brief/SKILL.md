---
name: shift-brief
description: Write a dispatcher shift handover from the running dispatchd server over MCP. Use when asked for a shift brief, handover, or a summary of the board.
---

# Shift brief

Write the handover a dispatcher would give the next shift, from the live picture on the `dispatch` MCP server (see `.mcp.json`; start a server first with `cargo run --release -- serve`, or `serve --replay <file>` offline).

1. Call `ops_overview`. Note the data time, the mode (live or replay), and any feed that is not `ok`. If traffic or SIGMETs are degraded or down, say so first: everything below depends on them.
2. Call `list_alerts` with level `warning`, then `caution`. For the five most urgent (lowest ETA, highest level) call `flight_brief`.
3. For each airport that appears as a destination or nearest airport in more than one alert, call `airport_conditions`.
4. Write the brief, in this order:
   - **Feeds**: one line, healthy or what's wrong and since when.
   - **Open warnings**: flight, hazard, ETA, altitude, and whether pilot reports back it up. Quote only numbers the tools returned.
   - **Watch list**: cautions that will become warnings within 15 minutes.
   - **Unacknowledged**: count, and the oldest.
   - **Airports**: any IFR or LIFR among those checked.
5. Do not acknowledge alerts unless the user asks. If they do, use `acknowledge_alert` with a note that says what was checked.

Keep it under 250 words. Use "they" for crews and dispatchers. Say plainly that this is decision support on public data and not for operational use if the brief will be shared.
