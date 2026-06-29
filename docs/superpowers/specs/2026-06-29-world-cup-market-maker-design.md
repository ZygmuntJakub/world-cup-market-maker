# World Cup In-Play Market Maker — Design Spec

**Date:** 2026-06-29  
**Hackathon:** TxODDS Trading Tools and Agents — Superteam Earn World Cup Track  
**Prize pool:** $16,000 USDT (1st: $10k, 2nd: $4k, 3rd: $2k)  
**Deadline:** 2026-07-19 23:59 UTC  
**Stack:** Rust, Solana devnet, TxLINE API, TxODDS Trading Protocol  

---

## What We're Building

An autonomous in-play market maker bot for World Cup matches. The bot acts like a bookmaker on a peer-to-peer exchange: it continuously quotes bid and ask prices on match outcomes, earns the spread between them, and manages its risk exposure. All positions are recorded and settled on Solana devnet via TxODDS's existing on-chain trading protocol — no custom Anchor program required.

The bot runs unattended for the full duration of the tournament, processing 104 matches.

---

## Core Concepts

**Market making:** Instead of predicting outcomes, the bot quotes both sides simultaneously:
- Bid: "I'll buy 'Brazil wins' for 0.72 USDC"
- Ask: "I'll sell 'Brazil wins' for 0.78 USDC"

The 0.06 USDC spread is the bot's profit on matched pairs, regardless of the match result.

**Fair value:** The midpoint of the spread, derived from the bot's own Poisson model rather than copying TxLINE odds. This gives the bot a mathematically defensible, independent estimate of each outcome's probability.

**Inventory risk:** If only one side fills (e.g., many buyers, no sellers), the bot carries a directional position. The Position Manager limits this exposure and skews quotes to attract the missing side.

---

## Architecture

```
TxLINE SSE Streams
  ├── /odds/stream   → consensus odds from 50+ bookmakers
  └── /scores/stream → live score, minute, match events
           │
           ▼
    [model.rs] Poisson Fair Value Engine
      Inputs:  current score, minutes played, pre-match λ
      Output:  P(home win), P(draw), P(away win), fair_value per outcome
           │
           ▼
    [quoter.rs] Quoting Engine
      spread = base_spread × entropy_mult × inventory_mult × volatility_mult
      bid    = fair_value - half_spread
      ask    = fair_value + half_spread
           │
           ▼
    [positions.rs] Position Manager
      - tracks net exposure per match (limit: 10% of capital)
      - three protection levels: yellow / red / circuit breaker
      - computes P&L split: spread income vs inventory P&L
           │
           ▼
    [trading.rs] TxODDS Protocol Client
      POST /trading/offer  → posts bid and ask as on-chain offers
      GET  /trading/stream → listens for accepted offers
      Settlement:          automatic via TxODDS Solana program after match
```

---

## Components

### 1. TxLINE Client (`txline.rs`)

Connects to two SSE streams simultaneously using `reqwest` + `eventsource-stream`:

- `/odds/stream` — reconnects on drop, feeds latest consensus odds to model as reference
- `/scores/stream` — triggers immediate Poisson recalculation on every goal, card, or match state change

Also calls `/odds/snapshot/{fixtureId}` on startup to get pre-match baseline odds for λ estimation.

### 2. Poisson Fair Value Engine (`model.rs`)

Estimates the probability of each match outcome from the current in-play state.

**Lambda estimation (pre-match):**

Normalize TxLINE odds to remove bookmaker margin, then find (λ_home, λ_away) via numerical minimization:
```
implied_home = (1 / odds_home) / (1/odds_home + 1/odds_draw + 1/odds_away)
implied_draw = ...
implied_away = ...

minimize |P_poisson(W | λ_h, λ_a) - implied_home|²
       + |P_poisson(D | λ_h, λ_a) - implied_draw|²
       + |P_poisson(L | λ_h, λ_a) - implied_away|²
```
Implemented as a grid search over λ ∈ [0.1, 4.0] with 0.05 step, then Brent's method to refine. Pre-match λ values are stored and used as the base for all in-play updates.

**In-play update with score-state adjustment:**
```
minutes_remaining = 90 - current_minute
score_diff        = home_goals - away_goals

# Teams behind press harder; teams ahead protect the lead
home_pressure = if score_diff < 0 { 1.3 } else if score_diff > 0 { 0.8 } else { 1.0 }
away_pressure = if score_diff > 0 { 1.3 } else if score_diff < 0 { 0.8 } else { 1.0 }

λ_remaining_home = λ_home × (minutes_remaining / 90) × home_pressure
λ_remaining_away = λ_away × (minutes_remaining / 90) × away_pressure
```

**Outcome probabilities:**
For each pair (goals_home_additional, goals_away_additional), compute joint Poisson probability and sum into P(home win), P(draw), P(away win). Bot iterates k = 0..=8 goals per team.

**Fair value conversion — three market types:**

The bot makes markets on three outcome types simultaneously:

*1X2 (match winner):*
```
fair_value("home wins") = P(home win)
fair_value("draw")      = P(draw)
fair_value("away wins") = P(away win)
```

*Over/Under 2.5 goals:*
```
P(total goals <= 2) = Σ P(home=h) × P(away=a)  for all h+a <= 2
P(over 2.5)  = 1 - P(total goals <= 2)
P(under 2.5) = P(total goals <= 2)
fair_value("over 2.5")  = P(over 2.5)
fair_value("under 2.5") = P(under 2.5)
```
Uses the same Poisson λ values — zero additional modeling cost.

*Next goal (home / away / no goal before end):*
```
P(no more goals) = P(home adds 0) × P(away adds 0)
P(home scores next) = P(home adds >= 1) × P(away adds 0 before home)
P(away scores next) = symmetric
```
Higher-frequency market — reprices after every goal, provides more demo activity.

### 3. Quoting Engine (`quoter.rs`)

Calculates bid/ask around fair value. Spread is a product of three multipliers:

**Entropy multiplier** (how uncertain is the outcome?):
```
entropy = -Σ P(x) × log₂(P(x))
mult    = 0.5 + (entropy / max_entropy) × 2.5
```
Range: 0.5× (near-certain result) → 3.0× (three-way toss-up).

**Inventory multiplier** (is the bot too exposed on one side?):
```
skew    = net_position / position_limit   (−1.0 to +1.0)
mult    = 1.0 + |skew| × 0.8
```
Also shifts the spread midpoint toward the overexposed side (skewing), attracting the missing counterparty.

**Volatility multiplier** (has something just changed?):
```
seconds_since_last_event < 60  → mult = 3.0  (goal just scored)
last_5_minutes_of_match        → mult = 1.5
otherwise                      → mult = 1.0
```

**TxLINE divergence trigger** (market knows something the model doesn't):
```
txline_implied = 1 / txline_odds_home  (normalised)
model_prob     = P(home win) from Poisson

if |txline_implied - model_prob| > 0.05:
    spread × 2.0   # widen immediately
    log warning    # flag for inspection
```
This protects against adverse selection when TxLINE consensus shifts faster than the bot's model can catch up (e.g., injury news).

**Final spread:**
```
base_spread  = 0.02 USDC
half_spread  = (base_spread × entropy_mult × inventory_mult × volatility_mult) / 2
bid          = fair_value − half_spread
ask          = fair_value + half_spread
```

Quotes are refreshed every 5 seconds, or immediately on any score event.

### 4. Position Manager (`positions.rs`)

Tracks exposure and P&L across all active matches.

**Exposure limits:**
```
CAPITAL             = 1000 USDC (configurable in config.toml)
MAX_EXPOSURE_MATCH  = CAPITAL × 0.10
YELLOW_THRESHOLD    = MAX_EXPOSURE_MATCH × 0.70  → activate skewing
RED_THRESHOLD       = MAX_EXPOSURE_MATCH × 0.90  → stop new offers
CIRCUIT_BREAKER     = CAPITAL × 0.20 total loss  → halt all activity
```

**P&L tracking:**
- **Spread income:** locked in when both sides of a pair fill (guaranteed profit)
- **Inventory P&L:** realised after match settlement (uncertain, depends on outcome)

Both are tracked separately and displayed on the dashboard.

### 5. TxODDS Trading Client (`trading.rs`)

Integrates with TxODDS's existing on-chain protocol:

- `POST /trading/offer` — submits a Borsh-serialized, Ed25519-signed offer with predicate (e.g., "home team wins"), stake, odds, and expiration
- `GET /trading/stream` — SSE stream listening for `TradeMatched` events to update position state
- `POST /trading/offer/cancel` — cancels stale offers when quotes shift significantly
- Settlement is handled automatically by TxODDS's Solana program after the match ends — the bot does not need to call any resolution function

Authentication: long-lived API token stored in `config.toml`, activated via `/token/activate` on first run.

---

## Project Structure

```
world_cup/
├── Cargo.toml              # workspace
├── config.toml             # API keys, keypair path, capital, limits
├── crates/
│   ├── bot/
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── main.rs     # startup, config loading, task orchestration
│   │       ├── txline.rs   # SSE client for odds + scores
│   │       ├── model.rs    # Poisson fair value engine
│   │       ├── quoter.rs   # spread calculation
│   │       ├── positions.rs # exposure tracking, P&L
│   │       └── trading.rs  # TxODDS protocol client
│   └── taker/
│       ├── Cargo.toml
│       └── src/
│           └── main.rs     # demo counterparty: randomly accepts bot offers
└── docs/
    └── superpowers/
        └── specs/
            └── 2026-06-29-world-cup-market-maker-design.md
```

### Key dependencies

| Crate | Purpose |
|---|---|
| `tokio` | async runtime |
| `reqwest` | HTTP + SSE streaming |
| `eventsource-stream` | SSE parsing |
| `serde` / `serde_json` | JSON (de)serialisation |
| `solana-sdk` | keypair, signing |
| `solana-client` | devnet RPC |
| `ratatui` | terminal dashboard (CLI) |
| `axum` | web dashboard HTTP server |
| `tokio-tungstenite` | WebSocket for web dashboard live updates |
| `clap` | CLI flags |
| `toml` | config parsing |
| `borsh` | offer serialisation for TxODDS protocol |

---

## Config (`config.toml`)

```toml
[txline]
api_token = "..."          # long-lived token from /token/activate
guest_jwt = "..."          # short-lived, auto-refreshed

[solana]
keypair_path = "~/.config/solana/id.json"
rpc_url      = "https://api.devnet.solana.com"

[risk]
capital_usdc          = 1000.0
max_exposure_pct      = 0.10   # 10% per match
yellow_threshold_pct  = 0.70
red_threshold_pct     = 0.90
circuit_breaker_pct   = 0.20   # halt if total loss > 20% of capital

[quoting]
base_spread           = 0.02
post_goal_mult        = 3.0
endgame_mult          = 1.5    # last 5 minutes
quote_refresh_secs    = 5
offer_expiry_secs     = 30
```

---

## Dashboard Layout (ratatui)

```
┌─ CAPITAL ────────────────┐  ┌─ ACTIVE MATCHES ─────────────────────────────┐
│  Total:    1 043.20 USDC │  │  BRA vs GER  74'  1:1   exp: 67/100 USDC  🟡 │
│  P&L:        +43.20 USDC │  │  FRA vs ARG  32'  0:0   exp: 23/100 USDC  🟢 │
│  Spread:     +61.80 USDC │  │  ENG vs ESP  88'  2:1   exp: 91/100 USDC  🔴 │
│  Inventory:  -18.60 USDC │  └──────────────────────────────────────────────┘
└──────────────────────────┘
┌─ LIVE QUOTES: BRA vs GER ─────────────────────────────────────────────────┐
│  Outcome       Fair Value    Bid      Ask     Spread   Filled              │
│  Brazil win    0.226         0.176    0.276   0.100    8 / 3               │
│  Draw          0.644         0.604    0.684   0.080    2 / 5               │
│  Germany win   0.130         0.095    0.165   0.070    1 / 1               │
└────────────────────────────────────────────────────────────────────────────┘
┌─ RECENT TRADES ────────────────────────────────────────────────────────────┐
│  14:32:01  SOLD  BRA wins  ×1  @ 0.805  (was fair: 0.775)  spread: +0.030 │
│  14:31:44  BOUGHT BRA wins ×1  @ 0.745                      spread: +0.030 │
│  14:28:11  SOLD  GER wins  ×1  @ 0.165                      pending        │
└────────────────────────────────────────────────────────────────────────────┘
```

---

## Dashboard

Two interfaces run simultaneously — both served from the same bot process:

**CLI (ratatui):** full-featured terminal dashboard for operators, shows all active matches, live quotes, recent trades, P&L breakdown.

**Web dashboard (`axum` + WebSocket):** single-page HTML served at `http://localhost:3000`. Receives live updates via WebSocket from the bot. Designed for judges and demo video — accessible without a terminal, visible on any device.

Web dashboard layout:
```
┌─────────────────────────────────────────────────────────┐
│  🤖 TxLINE Market Maker    Capital: 1 043.20 USDC       │
│  P&L: +43.20 (+4.3%)   Spread income: +61.80            │
├─────────────────────────────────────────────────────────┤
│  ACTIVE MATCHES                                          │
│  BRA vs GER  74'  1:1  🟡  exp 67/100 USDC             │
│  FRA vs ARG  32'  0:0  🟢  exp 23/100 USDC             │
├─────────────────────────────────────────────────────────┤
│  LIVE QUOTES — BRA vs GER                               │
│  Brazil win   bid 0.176  ask 0.276  (fair: 0.226)       │
│  Draw         bid 0.604  ask 0.684  (fair: 0.644)       │
│  Over 2.5     bid 0.312  ask 0.388  (fair: 0.350)       │
├─────────────────────────────────────────────────────────┤
│  RECENT TRADES                          [Solana tx link] │
│  14:32  SOLD BRA wins ×1 @ 0.805  spread +0.030         │
│  14:31  BOT BRA wins  ×1 @ 0.745                        │
└─────────────────────────────────────────────────────────┘
```

Each trade shows a Solana devnet explorer link — judges can verify on-chain settlement directly from the dashboard.

---

## Demo Setup

```
Terminal 1:  cargo run -p bot    -- --config config.toml
             (starts ratatui CLI + web dashboard on :3000)
Terminal 2:  cargo run -p taker  -- --config config.toml --delay 10s
Browser:     http://localhost:3000
```

The `taker` binary simulates a realistic market with two behaviours:

**Random taker (80% of trades):** accepts a random open offer every 10–20 seconds — simulates retail flow.

**Smart taker (20% of trades):** compares bot's ask against its own Poisson estimate; if bot's ask is >3% above smart taker's fair value, takes the offer — simulates arbitrageurs. Creates adverse selection pressure and triggers the divergence multiplier visibly in the dashboard.

The split is configurable (`[taker] smart_ratio = 0.20`). During demo, set to 0.5 to show the bot widening spreads under pressure.

---

## Demo Video Script (5 minutes)

**0:00–0:45 — Problem & context**
"Professional sports trading desks need a market maker that reacts in milliseconds to in-play data. TxLINE gives us that data. Here's a bot that uses it."

**0:45–2:00 — Live bot running during a real WC match**
Show web dashboard. Real TxLINE SSE data flowing in. Quotes updating. Explain bid/ask in one sentence. Point to Solana devnet links.

**2:00–3:00 — Goal scored**
Score event triggers immediate reprice. Show spread widening (volatility multiplier ×3). Show model recalculating Poisson probabilities live. Spread normalises after 60 seconds.

**3:00–4:00 — Smart taker hits the bot**
Increase smart_ratio to 0.5. Bot detects adverse selection via TxLINE divergence trigger. Spread widens, skewing kicks in. Bot defends its inventory. P&L dashboard updates in real-time.

**4:00–5:00 — Architecture & code**
Show model.rs Poisson calculation (10 lines). Show positions.rs circuit breaker. "This runs unattended for all 104 World Cup matches. Zero human input after deploy."

---

## Development Timeline (21 days)

| Days | Milestone |
|---|---|
| 1–3 | TxLINE SSE client — odds + scores streams, reconnect logic, snapshot endpoint |
| 4–7 | Poisson model — λ estimation (grid search + Brent), score-state adjustment, unit tests |
| 8–10 | Quoting Engine — four multipliers including TxLINE divergence trigger |
| 11–13 | Position Manager — exposure limits, P&L split, circuit breaker |
| 14–16 | TxODDS trading integration — three market types live on devnet |
| 17–18 | ratatui CLI + axum web dashboard + WebSocket live updates |
| 18–19 | taker bot (random + smart) + end-to-end demo run during real WC match |
| 19–20 | Demo video (Loom) + README + technical documentation |
| 21 | Submission on Superteam Earn |

---

## Submission Checklist

- [ ] Demo video (Loom, ≤5 min): live dashboard, offer flow, settlement
- [ ] Public GitHub repo with README
- [ ] Deployed devnet endpoint or working API
- [ ] Technical docs: TxLINE endpoints used, architecture overview
- [ ] TxLINE API feedback section

---

## What Makes This Win

1. **Own mathematical model** (Poisson + score-state adjustment) — not a TxLINE wrapper, numerically calibrated λ, judges see "defensible logic"
2. **Three market types** (1X2, Over/Under, Next Goal) — more activity, more P&L, more impressive demo
3. **Dynamic spread** — four multipliers including TxLINE divergence trigger, reacting in real-time
4. **Real on-chain settlement** — TxODDS protocol, no simulated positions
5. **Production architecture** — capital limits, circuit breaker, reconnect logic, config file
6. **Realistic demo** — smart taker creates adverse selection pressure, shows bot defending itself
7. **Clean Rust** — zero unsafe, unit-tested model, async throughout
