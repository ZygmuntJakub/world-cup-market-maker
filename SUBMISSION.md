# Submission — In-Play Market Maker (Trading Tools and Agents)

Draft answers for the Superteam Earn submission form. Deadline: **July 19, 2026, 23:59 UTC**.

## Links

- **Demo video:** _(record ≤5 min, Loom/YouTube — see `DEMO_SCRIPT.md`)_
- **Public repo:** https://github.com/ZygmuntJakub/world-cup-market-maker _(flip to public before submitting!)_
- **Live application:** http://144.91.101.159:3000/ — web dashboard over the running bot; REST API at `/fixtures`, `/positions`, `/dashboard-data`

## Project description

An autonomous in-play market maker for World Cup matches, built in Rust on TxLINE's live odds and score streams. It prices all five legs of two markets (1X2 + Over/Under 2.5) with its own Poisson goal model, quotes bid/ask spreads that breathe with the match — widening on goalmouth danger, post-goal uncertainty, and model/market divergence — and manages inventory through a hard worst-case-exposure risk gate. A seeded simulated counterparty trades against the quotes so the full loop (price → quote → fill → risk → settle → P&L) runs end to end, unattended, for every fixture of the tournament simultaneously.

It has been running continuously on a VPS since the group stage, recording every TxLINE event to per-fixture NDJSON files. Because the engine is driven entirely by event timestamps — never the wall clock — any recorded match replays through the identical code path and reproduces the exact same quotes and trades. The demo stays alive and verifiable after the tournament ends.

## Technical highlights

- **Deterministic engine.** All quote-affecting timing (danger windows, post-goal blackout, spread multipliers) is keyed to TxLINE event timestamps. Replay = live, bit for bit. Judges can verify the demo by replaying our recordings.
- **Poisson fair value with regime handling.** Pre-match λ estimated by grid search against TxLINE's de-vigged 1X2 consensus, rescaled live by time remaining and score state; extra time and penalty shootouts have explicit pricing regimes.
- **Volatility-aware quoting.** Half-spread = base × entropy × danger × phase × divergence. A rolling 60-second danger meter (shots, corners, high-danger possessions from the score stream's play-by-play actions) widens quotes around goalmouth pressure before goals happen.
- **Real risk management.** Every fill passes a pre-trade check against portfolio-wide worst-case loss over the six real outcome combinations (3 results × 2 goal totals); books settle automatically on the `game_finalised` event (penalty shootouts settle from the `Score.PE` breakdown) and realized P&L flows back into trading capital.
- **On-chain verified settlement.** Every settlement is audited against the Merkle root TxODDS anchors on Solana: the bot fetches a proof from `/api/scores/stat-validation` and runs `Txoracle::validate_stat` as a read-only simulation (no wallet, no fees, no transactions). The dashboard badges each finished match "score verified on Solana · slot N" — our P&L is cryptographically auditable by anyone with an RPC endpoint. Borsh encoding, PDA derivation, and the transaction wire format are hand-rolled in ~300 lines of Rust with no Solana SDK dependency.
- **Cross-venue divergence radar.** Every fixture is also resolved to its Polymarket match markets and the venue's live CLOB midpoints stream next to our TxLINE-calibrated fair value, per leg, with the gap flagged when it reaches tradable size. It grounds the bot in a real venue: when a goal hits, TxLINE reprices in seconds while the prediction market lags — the dashboard shows that spike live, quantifying exactly what professional data is worth against a market with real money on it.
- **Production posture.** systemd services, restart-safe state persistence (tail offsets + match states), one shared SSE connection pair reused by recorder and bot to respect per-IP stream limits, read-only REST API + React dashboard served by the bot itself.

## TxLINE endpoints used

| Endpoint | Use |
|---|---|
| `POST /auth/guest/start` | guest JWT (activation script) |
| on-chain `subscribe()` + `POST /api/token/activate` | long-lived API token |
| `GET /api/fixtures/snapshot` | fixture id → team names |
| `GET /api/odds/stream` (SSE) | live consensus 1X2 odds (`1X2_PARTICIPANT_RESULT`), pre-match vs in-running flag |
| `GET /api/scores/stream` (SSE) | score, clock, phase (`StatusId`), play-by-play actions, final `Score` breakdown incl. penalty shootouts |
| `GET /api/scores/stat-validation` + on-chain `Txoracle::validate_stat` | Merkle proofs for final scores, verified against the `daily_scores_roots` PDA on Solana (read-only simulation) |

## TxLINE API feedback

**What we liked.** The SSE streams are fast, consistent, and genuinely granular — the play-by-play actions in the scores stream are rich enough to build a real-time volatility signal (our danger meter) without any extra data source. One normalized schema across all 104 fixtures meant zero per-competition special-casing. The `validate_stat` / `daily_scores_merkle_roots` on-chain anchoring is well documented and genuinely works — we built our trustless settlement audit on it, and the read-only simulation pattern (no wallet needed) makes it free to adopt. One doc gap: the `ts` argument must be the batch's `minTimestamp`, not the event's own `Ts` — only the reference client reveals this.

**Where we hit friction.**
- The real payload field semantics (`Stats` keyed by numeric strings, `"1"`/`"2"` = home/away goals; `StatusId` values; `Clock` occasionally absent; full-time `clock_adjustment` carrying `Seconds: 0`) had to be reverse-engineered from live traffic — the OpenAPI spec alone doesn't get you there. A field reference with example in-play payloads would save every team days.
- **The cumulative `Stats` goal counters retain VAR-disallowed goals.** Portugal–Croatia finalised with `Stats` 2-2 while the official `Score.Total` said 2-1 — anyone settling markets off `Stats` settles the wrong result. Worse for trustless use-cases: the on-chain Merkle anchoring reflects the same `Stats`, so `validate_stat` "proves" the contaminated counter. We settle from `Score.Total` and treat the on-chain check as a feed-integrity audit; documenting this distinction (and ideally anchoring the official `Score` breakdown too) would matter a lot for settlement-grade consumers.
- New knockout fixtures appear in the odds stream days before `GET /api/fixtures/snapshot` knows their team names, so name resolution needs client-side re-polling.
- SSE connections are limited per source IP (undocumented, discovered empirically) — we architected around it by having one recorder process own the streams and the trading bot tail its files.
- The on-chain trading protocol (`create_intent`/`execute_match`) has no REST surface or docs; we recovered PDA seeds from devnet transactions but ultimately scoped on-chain settlement out, as judging focuses on data integration.

## Team

Jakub Zygmunt (solo).
