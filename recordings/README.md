# Recordings

Raw TxLINE SSE captures, one NDJSON file per fixture, written by the
recorder (`bot --record`). Every line is one event exactly as the wire
delivered it, wrapped in a tiny envelope:

```json
{"stream": "odds" | "scores", "ts": <receipt ms>, "data": { ...raw TxLINE payload... }}
```

- `stream: "odds"` — consensus prices (`SuperOddsType`, `Prices` ×1000,
  `InRunning`, `MarketPeriod`); the engine prices off the de-vigged
  full-match 1X2 only.
- `stream: "scores"` — play-by-play (`Action`, `Stats` counters, `Clock`,
  `StatusId`, official `Score` breakdown, `Seq` for on-chain proofs).

## Committed sample: Netherlands – Morocco (18172280)

One complete round-of-32 match — 78,078 events from pre-match through a
1-1 regulation draw, extra time, and a penalty shootout to the final
`game_finalised`. It's the match the demo replays, kept in the repo so a
fresh clone can reproduce the whole pipeline with no VPS access:

```bash
cargo run --release -p bot -- \
  --replay recordings/18172280_Netherlands_vs_Morocco.ndjson \
  --replay-speed 100 --skip-prematch
# dashboard: http://localhost:3000
```

The engine is keyed to event timestamps, never the wall clock, so the
replay reproduces the live run's quotes, fills, settlement, and notary
chain entries bit for bit (see `crates/bot/src/engine.rs`).

Everything else under this directory (other fixtures, tail-state files,
`analytics/` Polymarket samples) is produced at runtime and deliberately
untracked; the full tournament archive lives on the VPS with an offsite
backup (`scripts/backup.sh`).
