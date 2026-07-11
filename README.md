# World Cup In-Play Market Maker

An autonomous market-making bot for World Cup matches, built for the TxODDS
**Trading Tools and Agents** hackathon (TxLINE track). It ingests TxLINE's
live odds and score streams, prices every outcome with its own Poisson model,
quotes bid/ask spreads that widen and tighten with match volatility, and
tracks position risk in real time — fully unattended, no human input after
launch.

A seeded simulated counterparty ("taker") trades against the bot's quotes so
a recorded match can be replayed later and still show a live, working system
even after the tournament has ended.

## How it works

```
TxLINE SSE (/api/odds/stream, /api/scores/stream)
        │
        ▼
   engine.rs  ── recomputes on every event, keyed by event timestamp
        │           (deterministic: no wall-clock dependency)
        ├──▶ model.rs     Poisson fair-value engine (λ estimation, score-state
        │                 adjustment, extra time / penalties handling)
        ├──▶ quoting.rs   bid/ask spread = base × entropy × danger × phase ×
        │                 divergence multipliers
        ├──▶ position.rs  per-leg P&L, VWAP, worst-case exposure, risk gate
        └──▶ taker.rs     simulated counterparty, seeded RNG, hits live quotes
        │
        ▼
   api.rs  (axum)     read-only REST API over the live engine state
```

Because the engine's timing is driven entirely by event timestamps (not
`SystemTime::now()`), replaying a recorded match reproduces the exact same
quotes and trade sequence as the original live run — the demo is fully
reproducible.

## Quick start

```bash
cp config.toml.example config.toml
# fill in [txline] jwt / api_token — see "Getting TxLINE credentials" below
cargo test                                    # 75 tests
cargo run -p bot -- --run                     # live: SSE → quotes → API on :3000
```

### Modes

| Flag | What it does |
|---|---|
| `--run` | Live loop: subscribes to TxLINE SSE, prices and quotes every fixture, runs the taker, serves the API. |
| `--record <dir>` | Captures raw SSE to `<dir>/<fixtureId>_<teams>.ndjson`, one file per match. |
| `--replay <file>` | Replays a recorded match through the same engine used by `--run`. Prints a live-looking dashboard and keeps the API serving after the match ends, so it stays testable post-tournament. |
| `--replay-speed <f64>` | `0.0` = no delay (dump instantly), `1.0` = real time, `10.0` = 10× (default `1.0`). |
| `--skip-prematch` | Feed the recording's pre-match hours through instantly; pacing starts at the first in-play event. |
| `-c, --config <path>` | Config file path (default `config.toml`). |

### Getting TxLINE credentials

```bash
cd scripts
npm install
npx tsx activate.ts devnet /path/to/solana-keypair.json
```

This performs the documented activation flow (`POST /auth/guest/start` →
on-chain `subscribe()` → `POST /api/token/activate`) and writes
`jwt`/`api_token` to `scripts/txline-tokens.toml` — copy those into
`config.toml`.

## REST API

Served on `[web] port` (default `3000`) whenever the bot is running in
`--run` or `--replay` mode.

| Endpoint | Returns |
|---|---|
| `GET /health` | `{"status":"ok"}` |
| `GET /fixtures` | Summary (minute, score, phase, quoting) for every fixture the engine has seen |
| `GET /fixtures/:id` | Full bid/ask quote for all five legs + exposure, or `404` |
| `GET /positions` | Portfolio: capital, realized P&L, exposure %, per-fixture net stakes |
| `GET /dashboard-data` | One aggregate payload (fixtures + full quotes + portfolio) — powers the web dashboard below |

```bash
curl localhost:3000/fixtures
curl localhost:3000/fixtures/18172469
curl localhost:3000/positions
```

## Web dashboard

A React + Tailwind dashboard lives in `dashboard/` and is served by the bot
itself at `/` — no separate hosting, same-origin API calls, works against
both `--run` and `--replay`.

```bash
cd dashboard
npm install
npm run build     # builds straight into ../crates/bot/static
```

Then `cargo run -p bot -- --run` (or `--replay`) serves it at
`http://localhost:3000/`. It polls `/dashboard-data` every 2s and renders a
card per fixture (bid/ask for all five legs, spread, max loss) plus a
portfolio bar (capital, realized P&L, exposure %).

For UI iteration, `npm run dev` starts a hot-reloading Vite dev server on
`:5173` that proxies `/dashboard-data`, `/fixtures`, `/positions`, `/health`
to a bot running on `:3000` — no CORS setup needed, just run the bot and
`npm run dev` side by side.

## Polymarket shadow executor

`scripts/sniper/live_scan.py` scans logical cross-market relations and feeds
only depth-fillable candidates into a fail-closed shadow executor. It reads
both YES and NO books, uses each book's tick and minimum share size, applies
the market's fee schedule, prices a configurable slippage buffer, and reserves
the full basket cost as orphan risk because Polymarket batches are not atomic.

Sports taker orders are evaluated on a second snapshot after the venue's
one-second delay. Each FOK leg is simulated independently, so mixed-fill losses
are recorded instead of being counted as arbitrage profit.

```bash
cd scripts/sniper
python3 live_scan.py \
  --slugs fifwc-nor-eng-2026-07-11 fifwc-arg-che-2026-07-11 \
  --paper-out paper-plans.ndjson

python3 shadow_report.py paper-plans.ndjson
```

The profitability gate defaults to `NO-GO` until at least 100 unique shadow
attempts across 30 fixtures have a positive event-clustered 95% bootstrap lower
bound and no partial batch fills.
The existing recorded sample currently produces zero persistence-filtered
catches at the configured two-cent threshold; it is research evidence, not a
profit claim.

No authenticated submission adapter is enabled. Any future adapter must use
CLOB V2, persist signed requests before POST, reconcile mixed batch responses
through the user stream plus REST, maintain the heartbeat dead-man switch, and
pass `scripts/sniper/compliance.py`. Polymarket currently classifies Poland as
close-only, so opening positions from a Polish IP must remain blocked.

## Pricing model

- **Fair value:** Poisson goal model. Pre-match λ (home/away scoring rate) is
  estimated by grid search against TxLINE's de-vigged 1X2 odds, then scaled
  by time remaining and current score state (a losing team's λ is boosted
  1.3×, a leading team's damped to 0.8×). Extra time uses a 120-minute
  baseline; penalties fall back to an empirical 51.5/48.5 home edge with
  O/U 2.5 settled directly from the current score.
- **Quoting:** half-spread = `base_spread × entropy × danger × phase ×
  divergence`, capped at 15%. Entropy widens quotes on genuine 3-way
  uncertainty; a rolling 60s "danger meter" (weighted by shots, corners,
  high-danger possessions) widens them around goalmouth action; a post-goal
  blackout (3× default) holds the wide spread for 120s after a goal; a
  divergence check widens further if the model disagrees with TxLINE's own
  consensus odds by more than a threshold.
- **Risk:** each fill is checked against `RiskConfig.max_exposure_pct`
  before being accepted — `Engine::try_apply_fill` computes the hypothetical
  worst-case loss across all fixtures (over the six real resolutions:
  3 results × 2 goal totals) and rejects the trade if it would breach the
  limit, rather than accepting unlimited inventory.
- **Settlement:** TxLINE's `game_finalised` event settles the fixture's
  book — 1X2 at the final score (penalty shootouts resolved from the
  `Score.PE` breakdown), O/U 2.5 from total goals. Realized P&L accrues to
  trading capital and settled books stop counting toward exposure, freeing
  risk capacity for matches still in play.
- **Cross-venue divergence radar:** each fixture is resolved to its
  Polymarket match event (their World Cup slugs are deterministic:
  `fifwc-<fifa3>-<fifa3>-<date>`) and the CLOB midpoints of the three
  binary markets are polled through the kickoff window — read-only, no
  wallet. The dashboard shows our TxLINE-calibrated fair value against
  the venue's live mid per leg; gaps ≥3¢ are flagged. When a goal hits,
  TxLINE reprices in seconds while the venue lags — that spike is the
  tradable edge professional data buys, measured on a real market.
- **On-chain verified settlement:** every settlement is then audited
  against the Merkle root TxODDS anchors on Solana. The bot fetches a
  proof from `/api/scores/stat-validation` and runs the deployed
  `Txoracle` program's `validate_stat` instruction as a *read-only
  simulation* — no wallet, no fees, no transactions (the fee payer is
  TxODDS' own publisher account, unsigned; `sigVerify: false`). A green
  "score verified on Solana · slot N" badge lands on the fixture card;
  a mismatch raises a loud alert instead. P&L is cryptographically
  auditable by anyone with an RPC endpoint. (`[solana]` in config;
  Borsh encoding, PDA derivation, and the transaction wire format are
  hand-rolled in `solana.rs` — no Solana SDK dependency.)

## Config (`config.toml`)

See `config.toml.example` for the full annotated template. Sections:
`[txline]` (auth), `[risk]` (capital and exposure thresholds), `[quoting]`
(spread multipliers), `[web]` (API port), `[taker]` (simulated counterparty
trade probability, stake range, RNG seed).

## Project layout

```
crates/bot/src/
├── main.rs      CLI, live loop, record/replay drivers, dashboard printer
├── engine.rs    wires txline → model/quoting/position per fixture
├── txline.rs    SSE client, wire → domain type conversion
├── model.rs     Poisson fair-value engine, danger meter
├── quoting.rs   bid/ask spread calculation
├── position.rs  P&L, VWAP, exposure, risk gate
├── taker.rs     seeded simulated counterparty
├── api.rs       axum REST API + serves the built dashboard from static/
├── recorder.rs  NDJSON record/replay
├── config.rs    TOML config structs
└── error.rs     BotError
crates/bot/static/   dashboard build output (generated, gitignored)

dashboard/       React + Vite + Tailwind web dashboard (see below)

scripts/
├── activate.ts  TxLINE guest-JWT → on-chain subscribe → API token activation
└── deploy.sh    VPS deploy + systemd unit for `--record`
```

## Testing

```bash
cargo test        # 75 tests: Poisson math, quoting multipliers, position
                   # P&L/risk gating/settlement, engine wiring, API endpoints
```

## TxLINE endpoints used

| Endpoint | Purpose |
|---|---|
| `POST /auth/guest/start` | Guest JWT (via `scripts/activate.ts`) |
| `POST /api/token/activate` | Long-lived API token, after on-chain `subscribe()` |
| `GET /api/fixtures/snapshot` | Fixture ID → team names, for dashboard/API labels |
| `GET /api/odds/stream` (SSE) | Live consensus 1X2 odds, filtered to `1X2_PARTICIPANT_RESULT` |
| `GET /api/scores/stream` (SSE) | Live score, clock, match phase (`StatusId`), and play-by-play actions |
| `GET /api/scores/stat-validation` | Merkle proof for a final-score stat — verified on-chain via `Txoracle::validate_stat` (read-only simulation) |

## TxLINE API feedback

- The score/odds SSE schema is clean and consistent once you know the real
  field names (`FixtureId`, `Ts`, `Stats` keyed by numeric strings `"1"`/`"2"`
  for home/away goals, `StatusId` for match phase) — none of this is
  obvious from the OpenAPI spec alone and had to be reverse-engineered from
  live payloads.
- The on-chain trading protocol (`create_intent` / `execute_match`) has no
  REST API and no public documentation — PDA seeds and instruction accounts
  had to be recovered empirically from devnet transactions. We ultimately
  decided not to build on it, since the hackathon's judging criteria are
  entirely about TxLINE data integration, not on-chain settlement.
- By contrast, `validate_stat` and the `daily_scores_merkle_roots` PDA *are*
  well documented — good enough that we built trustless settlement
  verification on them (see "On-chain verified settlement" above). One
  gotcha: the `ts` argument must be the batch's `minTimestamp`, not the
  event's own `Ts` — only the reference client reveals this.
