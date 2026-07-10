# Submission — In-Play Market Maker (Trading Tools and Agents)

Draft answers for the Superteam Earn submission form. Deadline: **July 19, 2026, 23:59 UTC**.

## Links

- **Demo video:** _(record ≤5 min, Loom/YouTube — see `DEMO_SCRIPT.md`)_
- **Public repo:** https://github.com/ZygmuntJakub/world-cup-market-maker _(flip to public before submitting!)_
- **Live application:** http://144.91.101.159:3000/ — web dashboard over the running bot; REST API at `/fixtures`, `/positions`, `/dashboard-data`
- **On-chain track record:** every settled match is a Memo transaction under the bot's notary account on devnet — auditable in any explorer

## Project description

An autonomous in-play market maker for World Cup matches, built in Rust on TxLINE's live odds and score streams. It prices all five legs of two markets (1X2 + Over/Under 2.5) with its own Poisson goal model, quotes bid/ask spreads that breathe with the match — widening on goalmouth danger, post-goal uncertainty, and model/market divergence — and manages inventory through a hard worst-case-exposure risk gate. A seeded simulated counterparty trades against the quotes so the full loop (price → quote → fill → risk → settle → P&L) runs end to end, unattended, for every fixture of the tournament simultaneously.

The premise: an autonomous trading agent is only as good as its accountability. So this bot doesn't just trade — it **proves** things. It proves the data it settled on is what TxODDS anchored on Solana; it publishes its own P&L as a tamper-evident hash chain on-chain; and when we suspected a latency edge over a real-money venue, we built the measurement instrument and published the number — even though the answer was no.

## What's genuinely new here

**1. A trust-but-verify settlement loop that survived a real disaster.** Every settlement is audited against the Merkle roots TxODDS anchors on Solana — a read-only `validate_stat` simulation, no wallet, no fees. The strongest evidence this architecture matters came uninvited: on July 7 the SSE feed stalled silently for 19 hours (TCP `ESTAB`, zero bytes) and two matches played entirely inside the gap. We reconstructed their final scores *from the proof endpoint itself* — `stat-validation` is backed by TxODDS' authoritative event log, so a systematic scan of the Merkle-proof space recovered results our recorder never received, and the on-chain verifier then independently confirmed them. The cryptographic audit trail doubled as disaster recovery. (The incident also produced an SSE idle-timeout watchdog — commit `d3905b4`.)

**2. A self-notarizing track record — which forced us to restate our own P&L in public.** After every traded settlement the bot autonomously publishes a Memo transaction on devnet carrying a chained SHA-256 over its entire settlement history — each memo commits to everything before it, so the published P&L cannot be quietly rewritten. Deduplication is stateless by design: the bot wipes local state on every restart and instead reads its own latest memo back from the chain — *the blockchain is the notary's memory*. If the recomputed chain ever disagrees with the published head, notarization halts loudly rather than fork the record.

This wasn't hypothetical. Mid-tournament we found a settlement-accounting bug: matched flow settled at a direction-pooled average price, silently destroying the spread income market making exists to earn — our published track record was materially understated. A normal codebase would just fix it and redeploy; here, the fixed rebuild no longer hashed to the published chain, and the notary refused to continue. So the correction is itself an on-chain event: the **v2 chain's genesis cryptographically commits to the frozen v1 head**, a plain-text restatement memo names the superseded chain and the reason, and the corrected history is republished. The wrong numbers stay on-chain forever next to the right ones — exactly like a public company restating earnings. Judges can verify both chains, and the diff between them *is* the bug, quantified.

**3. An honest cross-venue microstructure study — with a published negative result.** We resolved every fixture to its Polymarket market and recorded venue top-of-book next to our fair value (24,279 joined samples over 7 fixtures). Then we asked the question every "fast data" pitch hand-waves: *is the edge real?* The markout study (`scripts/analysis/`, report + plots in the repo) says no — simulated taker edge is ~zero-to-negative at every reaction latency 0–10s, and Polymarket repriced before our TxLINE-driven fair on 7/7 measurable goals (median lead ≥46s). Our calibration is fine (Brier 0.1662 vs the venue's 0.1656); our pipeline is late, not wrong. We publish the instrument and the number instead of the marketing claim.

**4. A settlement-grade data-integrity finding.** The cumulative `Stats` counters TxODDS anchors on-chain **retain VAR-disallowed goals** — Portugal–Croatia finalised with `Stats` 2-2 while the official `Score.Total` was 2-1. Anyone settling off the anchored counters settles the wrong result, and `validate_stat` will happily "prove" the contaminated value. We settle from `Score.Total` and treat the on-chain check as a feed-integrity audit, not a settlement oracle — a distinction that matters for every settlement-grade consumer of this infrastructure (details in the API feedback below).

## Technical highlights

- **Deterministic engine.** All quote-affecting timing (danger windows, post-goal blackout, spread multipliers) is keyed to TxLINE event timestamps, never the wall clock. Replay = live, bit for bit — judges can verify the demo by replaying our recordings, and the notary chain is reproducible from them too.
- **Poisson fair value with regime handling.** Pre-match λ estimated by grid search against TxLINE's de-vigged 1X2 consensus, rescaled live by time remaining and score state; extra time and penalty shootouts have explicit pricing regimes; 1X2 and O/U 2.5 settle as the 90-minute markets they are.
- **Volatility-aware quoting.** Half-spread = base × entropy × danger × phase × divergence. A rolling 60-second danger meter (shots, corners, high-danger possessions from the score stream's play-by-play actions) widens quotes around goalmouth pressure before goals happen.
- **Real risk management.** Every fill passes a pre-trade check against portfolio-wide worst-case loss over the six real outcome combinations (3 results × 2 goal totals); books settle automatically on the `game_finalised` event (penalty shootouts settle from the `Score.PE` breakdown) and realized P&L flows back into trading capital. A quote band withdraws markets on any leg priced outside 5%–95%: correct per-fill accounting revealed that one-sided risk gating quietly turns extreme-odds quoting into lottery-ticket collecting, so the MM now earns the spread, not the tails.
- **Hand-rolled Solana integration, both directions.** Reading: Borsh encoding, PDA derivation, and read-only `validate_stat` simulation (~300 lines of Rust, no Solana SDK). Writing: ed25519-signed SPL Memo transactions for the track-record notary. The dashboard badges each finished match "score verified on Solana · slot N" and links each settled match's notary memo to the explorer.
- **Cross-venue price radar, honestly labeled.** Polymarket CLOB prices stream next to our TxLINE-calibrated fair per leg, with the gap flagged at tradable size. It grounds the model in a venue with real money on it — as a benchmark, not an arb claim: our own markout study (point 3 above) measured which side actually reprices first, and the dashboard tells that story truthfully.
- **Production posture.** systemd services with a liveness watchdog, SSE idle-timeout reconnect (born from the July 7 incident), event-sourced state (every restart is a full deterministic rebuild from recordings), one shared SSE connection pair respecting per-IP stream limits, read-only REST API + React dashboard served by the bot itself.

## TxLINE endpoints used

| Endpoint | Use |
|---|---|
| `POST /auth/guest/start` | guest JWT (activation script) |
| on-chain `subscribe()` + `POST /api/token/activate` | long-lived API token |
| `GET /api/fixtures/snapshot` | fixture id → team names |
| `GET /api/odds/stream` (SSE) | live consensus 1X2 odds (`1X2_PARTICIPANT_RESULT`), pre-match vs in-running flag |
| `GET /api/scores/stream` (SSE) | score, clock, phase (`StatusId`), play-by-play actions, final `Score` breakdown incl. penalty shootouts |
| `GET /api/scores/stat-validation` + on-chain `Txoracle::validate_stat` | Merkle proofs for final scores, verified against the `daily_scores_roots` PDA on Solana (read-only simulation); also our authoritative recovery source after the July 7 feed outage |

Plus, on the Solana side: SPL Memo v2 + standard RPC (`sendTransaction`, `getSignaturesForAddress`) for the self-notarizing track record.

## TxLINE API feedback

**What we liked.** The SSE streams are fast, consistent, and genuinely granular — the play-by-play actions in the scores stream are rich enough to build a real-time volatility signal (our danger meter) without any extra data source. One normalized schema across all 104 fixtures meant zero per-competition special-casing. The `validate_stat` / `daily_scores_merkle_roots` on-chain anchoring is well documented and genuinely works — we built our trustless settlement audit on it, and the read-only simulation pattern (no wallet needed) makes it free to adopt. Unplanned bonus: because `stat-validation` is backed by your authoritative event log, it worked as a *recovery* source when our SSE connection silently stalled through two matches — we reconstructed both final scores from proofs alone and re-verified them on-chain. One doc gap: the `ts` argument must be the batch's `minTimestamp`, not the event's own `Ts` — only the reference client reveals this.

**Where we hit friction.**
- The real payload field semantics (`Stats` keyed by numeric strings, `"1"`/`"2"` = home/away goals; `StatusId` values; `Clock` occasionally absent; full-time `clock_adjustment` carrying `Seconds: 0`) had to be reverse-engineered from live traffic — the OpenAPI spec alone doesn't get you there. A field reference with example in-play payloads would save every team days.
- **The cumulative `Stats` goal counters retain VAR-disallowed goals.** Portugal–Croatia finalised with `Stats` 2-2 while the official `Score.Total` said 2-1 — anyone settling markets off `Stats` settles the wrong result. Worse for trustless use-cases: the on-chain Merkle anchoring reflects the same `Stats`, so `validate_stat` "proves" the contaminated counter. We settle from `Score.Total` and treat the on-chain check as a feed-integrity audit; documenting this distinction (and ideally anchoring the official `Score` breakdown too) would matter a lot for settlement-grade consumers.
- **SSE streams can stall silently** — established TCP, no error, no EOF, no data (observed once for ~19h across both streams). Server-side keepalive comments (`:` heartbeats) would let clients distinguish "quiet feed" from "dead pipe"; we now run a 60s idle-timeout reconnect on our side.
- New knockout fixtures appear in the odds stream days before `GET /api/fixtures/snapshot` knows their team names, so name resolution needs client-side re-polling. Occasionally a fixture gets odds coverage but no stats coverage at all (Argentina–Switzerland on July 7) — a coverage flag in the snapshot would let clients know not to wait for score events that will never come.
- SSE connections are limited per source IP (undocumented, discovered empirically) — we architected around it by having one recorder process own the streams and the trading bot tail its files.
- The on-chain trading protocol (`create_intent`/`execute_match`) has no REST surface or docs; we recovered PDA seeds from devnet transactions but ultimately scoped on-chain settlement out, as judging focuses on data integration.

## Team

Jakub Zygmunt (solo).
