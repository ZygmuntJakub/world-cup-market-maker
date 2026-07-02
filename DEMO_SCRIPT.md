# Demo video script (≤5 min)

The video is the single heaviest-weighted deliverable ("evaluated heavily based on the demo video" — absolute requirement to pass screening). Judges watch it after the tournament ends, so the replay segment carries the proof that the system works.

**Recording setup:** 1080p screen capture + voiceover. Have three things ready before recording:
1. Browser tab: live dashboard `http://144.91.101.159:3000/`
2. Terminal, repo root, ready to run:
   `cargo run --release -p bot -- --replay recordings/18172280_Netherlands_vs_Morocco.ndjson --replay-speed 100 --skip-prematch`
   (measured: the full 120'+pens match takes ~5.7 min at 60×, so 100× ≈ 3.5 min — rehearse once)
3. Browser tab: `http://localhost:3000/` (dashboard over the replay)

---

## 0:00–0:35 — The problem (over the live dashboard)

> "Bookmakers pull their markets the moment a match gets dangerous — right when traders most want a price. This is an autonomous in-play market maker built on TxLINE's live World Cup feeds. It never pulls its market: it prices every outcome itself, quotes a two-sided spread that widens with match volatility, and manages its own risk. No human input after launch."

Point at: several concurrent fixtures, bid/ask on all five legs, the portfolio bar.

## 0:35–1:20 — Live, since the group stage (still on VPS dashboard)

> "It's been running unattended on this server since the group stage — it has priced every World Cup match so far, live off TxLINE's SSE odds and scores streams. This is its track record: capital over every settled match."

Point at the **equity curve**, then scroll to the **settled-matches table**:

> "And you don't have to trust these numbers. Every green check means the final score was verified against the Merkle root TxODDS anchors on Solana — the bot fetches a proof and runs the deployed oracle program as a read-only simulation. No wallet, no fees. Our P&L is cryptographically auditable by anyone with an RPC endpoint."

Hover a card's "✓ score verified on Solana · slot N" badge.

## 1:20–3:40 — Replay a knockout thriller (the core segment)

Start the replay command; switch to the localhost dashboard.

> "Everything in the engine is keyed to TxLINE event timestamps — never the wall clock — so a recorded match replays through the identical code path and reproduces the exact same quotes and trades. This is Netherlands–Morocco, round of 32, at 40× speed."

Narrate as it plays (watch for these beats):
- **Kickoff:** "Pre-match, TxLINE flags odds as not in-running — the bot refuses to quote until the match is actually live."
- **Danger meter:** "Shots and corners from the play-by-play feed the danger meter — watch the spread widen around goalmouth pressure before anything happens."
- **A goal:** "Goal. The spread triples instantly — a post-goal blackout holds it wide for two minutes while the market re-finds its level, then it tightens back."
- **Taker fills:** "A simulated counterparty hits our quotes — every fill goes through a pre-trade risk gate that rejects trades that would push worst-case portfolio loss past the cap."
- **Extra time / penalties:** "Level after 120 minutes — the model switches regimes: penalties price off an empirical home edge, over/under settles from the actual score."
- **Final whistle:** "Match finalised — the book settles at the official result, including the shootout, and realized P&L lands in the portfolio."
- **~10s later:** "And there's the audit: the green badge — this settlement was just verified against the on-chain Merkle root, at that Solana slot."

## 3:40–4:30 — How TxLINE powers it (README architecture diagram or code)

> "Two TxLINE SSE streams drive everything: consensus 1X2 odds, and the scores stream with clock, phase, and play-by-play actions. A Poisson goal model fits scoring rates against TxLINE's de-vigged consensus, then rescales them live by time and score state. Quoting is a chain of multipliers — entropy, danger, phase, divergence — all deterministic, all tested; 75 unit tests cover the math."

Show briefly: README pipeline diagram, `model.rs`/`quoting.rs` file tree, `cargo test` output.

## 4:30–5:00 — Wrap

> "Production-ready posture: systemd services, restart-safe state, a read-only REST API, and this dashboard served by the bot itself. Everything you saw is reproducible from the public repo — clone it, replay the recordings, get bit-for-bit the same quotes."

End card: repo URL + live dashboard URL.

---

## Netherlands–Morocco beat sheet (at `--replay-speed 100 --skip-prematch`)

Measured full run: ~5.7 min at 60× → expect ~3.5 min at 100×. Order of
beats (times approximate, gap-capping compresses quiet stretches):

| ~when (100×) | what happens | narration beat |
|---|---|---|
| 0:00–0:40 | pre-kick coverage, "not quoting — match hasn't started yet" | bot refuses pre-match odds |
| ~0:40 | kickoff — quotes appear on all five legs | spread multipliers live |
| ~1:35 | **GOAL Netherlands 1-0** (73') | post-goal blackout: spread jumps 3× |
| ~1:55 | **GOAL Morocco 1-1** (~91' equalizer!) | blackout again, entropy spikes |
| ~2:10 | extra time | phase multiplier widens quotes |
| ~2:40 | penalty shootout | quoting stops, O/U settled from score |
| ~3:15 | `game_finalised` → book settles, realized P&L lands | settlement + capital update |

The match settles slightly negative (−6.55 USDC) — use it: "a chaotic
penalties match, and the risk gate capped the damage to single digits;
across the tournament the portfolio is up ~800." Point at the VPS
dashboard's aggregate P&L for the profitable big picture.

## Pre-recording checklist

- [ ] VPS dashboard shows finished matches with non-zero realized P&L and correct minutes/labels (deploy latest first)
- [ ] Replay rehearsed once; know the timestamps of the goal and the finalisation
- [ ] `cargo test` output fresh (75 passing) if showing it
- [ ] Repo flipped public + README renders correctly BEFORE recording the end card
- [ ] Mic check; kill notifications
