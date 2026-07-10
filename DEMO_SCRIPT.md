# Demo video script (≤5 min)

The video is the single heaviest-weighted deliverable ("evaluated heavily based on the demo video" — absolute requirement to pass screening). Judges watch it after the tournament ends, so the replay segment carries the proof that the system works.

**Recording setup:** 1080p screen capture + voiceover. Have four things ready before recording:
1. Browser tab: live dashboard `http://144.91.101.159:3000/`
2. Browser tab: Solana explorer, pre-opened on one of the notary memos
   (click "⛓ notarized" in the settled-matches table → explorer devnet view)
3. Terminal, repo root, ready to run:
   `cargo run --release -p bot -- --replay recordings/18172280_Netherlands_vs_Morocco.ndjson --replay-speed 100 --skip-prematch`
   (measured: the full 120'+pens match takes ~5.7 min at 60×, so 100× ≈ 3.5 min — rehearse once)
4. Browser tab: `http://localhost:3000/` (dashboard over the replay)

---

## 0:00–0:30 — The problem (over the live dashboard)

> "Bookmakers pull their markets the moment a match gets dangerous — right when traders most want a price. This is an autonomous in-play market maker built on TxLINE's live World Cup feeds. It never pulls its market: it prices every outcome itself, quotes a two-sided spread that widens with match volatility, and manages its own risk. No human input after launch."

Point at: several concurrent fixtures, bid/ask on all five legs, the portfolio bar.

## 0:30–1:30 — A track record you don't have to trust (still on VPS dashboard)

> "It's been running unattended on this server since the group stage — every World Cup match, live off TxLINE's SSE streams. This is its track record: capital over every settled match. And the premise of this project is that an autonomous agent is only as good as its accountability — so nothing here asks for your trust."

Scroll to the **settled-matches table**:

> "Two proofs per match. The green check: the final score was verified against the Merkle root TxODDS anchors on Solana — the bot fetches a proof and runs the deployed oracle program as a read-only simulation, no wallet, no fees. And the chain link: after every settlement the bot notarizes its own result on-chain — a Memo transaction carrying a chained hash of its entire history."

Click a "⛓ notarized" link → the pre-opened explorer tab:

> "Here's one on devnet. Fixture, final score, P&L, and the chain hash — each memo commits to everything before it, so this track record can't be quietly rewritten. The bot's memory of what it published *is* the blockchain: restart it from zero and it reads its own memos back before adding new ones."

Scroll the explorer to the restatement memo (or have it pre-opened in a second tab):

> "And we know this works, because it caught *us*. Mid-tournament we found an accounting bug — matched trades settled at an average price, which erased the spread income and understated every published result. We couldn't just fix it quietly: the corrected history no longer matched the chain, and the notary refused to continue. So the correction is public — this memo declares the restatement, names the superseded chain head, and the new chain's genesis commits to the old one. The wrong numbers stay on-chain forever, next to the right ones. That's the whole point."

## 1:30–3:30 — Replay a knockout thriller (the core segment)

Start the replay command; switch to the localhost dashboard.

> "Everything in the engine is keyed to TxLINE event timestamps — never the wall clock — so a recorded match replays through the identical code path and reproduces the exact same quotes and trades. This is Netherlands–Morocco, round of 32, at 100× speed."

Narrate as it plays (watch for these beats):
- **Kickoff:** "Pre-match, TxLINE flags odds as not in-running — the bot refuses to quote until the match is actually live."
- **Danger meter:** "Shots and corners from the play-by-play feed the danger meter — watch the spread widen around goalmouth pressure before anything happens."
- **A goal:** "Goal. The spread triples instantly — a post-goal blackout holds it wide for two minutes while the market re-finds its level, then it tightens back."
- **Taker fills:** "A simulated counterparty hits our quotes — every fill goes through a pre-trade risk gate that rejects trades that would push worst-case portfolio loss past the cap."
- **Extra time / penalties:** "Level after 120 minutes — the model switches regimes: penalties price off an empirical home edge, over/under settles from the actual score."
- **Final whistle:** "Match finalised — the book settles at the official result, including the shootout, and realized P&L lands in the portfolio."
- **~10s later:** "And there's the audit: the green badge — this settlement was just verified against the on-chain Merkle root, at that Solana slot."

(Note: the replay dashboard shows the *verification* badge but not a new notarization — the notary deliberately runs only on the production service, so demo replays can't spam the chain. If asked: that's a feature, mention it.)

## 3:30–4:20 — Honest data work (README / report plots)

> "Two findings from running this for real. First: we benchmarked our fair value against Polymarket — a prediction market with real money — expecting to show a latency edge. We built the measurement instrument and got the opposite answer: the venue repriced before our pipeline on seven out of seven goals. The full markout study, code and plots, is in the repo — we publish the number, not the marketing claim."

Show: `scripts/analysis/output/markout-report-2026-07-07.md` rendered, scroll past the lead-lag table and a plot.

> "Second: TxLINE's on-chain-anchored goal counters retain VAR-disallowed goals — we caught a match where the anchored counter said 2-2 but the official result was 2-1. The bot settles from the official score and treats the on-chain check as a feed-integrity audit. That distinction matters for anyone building settlement on this data — it's in our API feedback."

## 4:20–5:00 — Wrap (back on live dashboard)

> "One war story: mid-tournament, the SSE feed silently died for nineteen hours — established TCP, zero bytes. Two matches played entirely inside the gap. We recovered both final scores *from the proof endpoint itself* — the same Merkle infrastructure that audits our settlements doubled as disaster recovery, and the on-chain verifier confirmed the recovered results. That's what this architecture buys you."

> "Production posture: systemd services, an SSE idle-timeout watchdog born from that incident, event-sourced state — every restart is a full deterministic rebuild — a read-only REST API, and this dashboard served by the bot itself. Everything you saw is reproducible from the public repo: clone it, replay the recordings, get bit-for-bit the same quotes — and the same notary chain."

End card: repo URL + live dashboard URL + notary account on explorer.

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

Whatever this match settles at, use it honestly: every number, good or
bad, is notarized on-chain, and the restated accounting (see the
restatement beat above) is the proof we mean it. The honesty *is* the
pitch — same stance as the published NO-GO markout study.
(Re-measure the exact replay P&L in rehearsal — both the settlement
accounting and the risk-gate behavior changed on July 10, so all
previously noted P&L figures are stale.)

## Pre-recording checklist

- [ ] VPS dashboard shows finished matches with correct minutes/labels and "⛓ notarized" links in the settled table (deploy latest first)
- [ ] Notary chain complete: every settled match notarized (check `journalctl -u txline-bot | grep notarized` count vs table rows)
- [ ] Explorer tab pre-loaded on a notary memo tx (devnet cluster!) — cold-loading it on camera is slow
- [ ] Replay rehearsed once; know the timestamps of the goals and the finalisation; note the replay's settled P&L for the narration
- [ ] `cargo test` output fresh (95 passing) if showing it
- [ ] Markout report renders nicely (plots load) in whatever you'll show it in
- [ ] Repo flipped public + README renders correctly BEFORE recording the end card
- [ ] Mic check; kill notifications
