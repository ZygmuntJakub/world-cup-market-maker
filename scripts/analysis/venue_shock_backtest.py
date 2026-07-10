#!/usr/bin/env python3
"""Backtest for the "venue shock" trigger: use Polymarket's reaction as an
early-warning sensor that widens our spread before our own (slower)
TxLINE-driven pipeline reprices.

Motivation: the markout study showed PM reprices before our fair on 7/7
measurable goals (median lead >= 46s). We can't profitably take PM (NO-GO),
but we can use its movement defensively — a sharp PM move while our fair is
quiet almost certainly means a goal/red card we haven't seen yet, exactly
when a stale quote is most exposed to adverse selection.

Trigger (causal, computable online in the engine):
    fire when   max_leg |pm_mid(t) - pm_ref(t)|  >= theta      (PM jumped)
    and         max_leg |fair(t)   - fair_ref(t)| <= phi       (we are quiet)
    and         pm top-of-book spread on the jumping leg <= MAX_PM_SPREAD
                (junk-quote guard)
where the reference is the sample nearest to t - REF_SECS. Once fired, the
shock holds until our fair catches up (moves >= CATCHUP_FRAC * theta from
its level at fire time) or T_MAX elapses; then a refractory period applies.

Metrics per theta:
  - coverage: goals where a shock was already active when OUR sampled score
    changed (i.e. the stale-quote window was protected)
  - early-warning seconds: score-change time minus fire time
  - false positives: shocks with no score change within FP_WINDOW of firing
  - cost: % of in-play sample time spent shocked, split protective vs false

Usage:
    python3 scripts/analysis/venue_shock_backtest.py \
        [--data-dir recordings/analytics] [--out scripts/analysis/output]

Pure stdlib — no dependencies.
"""

from __future__ import annotations

import argparse
import json
import re
import statistics
from bisect import bisect_left
from collections import defaultdict
from datetime import datetime, timezone
from pathlib import Path

REF_SECS = 30.0          # reference lag for "did it move" comparisons
PHI = 0.03               # our fair counts as quiet below this move
MAX_PM_SPREAD = 0.05     # ignore PM jumps quoted through a wide/junk book
T_MAX = 120.0            # shock auto-expires after this many seconds
CATCHUP_FRAC = 0.75      # fair moving theta*this from fire level ends shock
REFRACTORY = 30.0        # seconds after a shock ends before re-arming
FP_WINDOW = 150.0        # no score change within this after fire => false
PRE_WINDOW = 120.0       # a fire within this before a goal counts toward it
THETAS = (0.05, 0.08, 0.10)

LEGS = ("home", "draw", "away")


def load_samples(data_dir: Path):
    """fixture_id -> time-sorted list of sample dicts."""
    by_fixture: dict[int, list[dict]] = defaultdict(list)
    for path in sorted(data_dir.glob("pm-samples-*.ndjson")):
        with path.open() as f:
            for line in f:
                line = line.strip()
                if not line:
                    continue
                try:
                    s = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if s.get("pm") and s.get("fair"):
                    by_fixture[s["fixture_id"]].append(s)
    for samples in by_fixture.values():
        samples.sort(key=lambda s: s["ts_ms"])
    return by_fixture


def labels_from_recordings(recordings_dir: Path) -> dict[int, str]:
    out: dict[int, str] = {}
    for p in recordings_dir.glob("*.ndjson"):
        m = re.match(r"(\d+)_(.+)$", p.stem)
        if m and not m.group(2).startswith("fixture_"):
            out[int(m.group(1))] = m.group(2)
    return out


def ref_value(samples: list[dict], times: list[float], i: int, ref_secs: float):
    """The sample nearest to (and not after) t_i - ref_secs, or None if the
    history is too short."""
    target = times[i] - ref_secs
    j = bisect_left(times, target)
    if j >= i:
        j = i - 1
    if j < 0:
        return None
    return samples[j]


def max_leg_move(now: list[float], ref: list[float]) -> tuple[float, int]:
    moves = [abs(a - b) for a, b in zip(now, ref)]
    best = max(range(len(moves)), key=lambda k: moves[k])
    return moves[best], best


def pm_spread_ok(sample: dict, leg: int) -> bool:
    top = sample.get("pm_top")
    if not top or leg >= len(top) or not top[leg]:
        return True  # no book data recorded — don't veto on absence
    bid, ask = top[leg].get("bid"), top[leg].get("ask")
    if bid is None or ask is None:
        return True
    return (ask - bid) <= MAX_PM_SPREAD


def score_changes(samples: list[dict]) -> list[tuple[float, str]]:
    """(t_seconds, 'h-a -> h-a') for every change of the sampled score."""
    events = []
    prev = None
    for s in samples:
        sc = tuple(s.get("score") or (0, 0))
        if prev is not None and sc != prev and s.get("in_running"):
            events.append((s["ts_ms"] / 1000.0, f"{prev[0]}-{prev[1]} -> {sc[0]}-{sc[1]}"))
        prev = sc
    return events


def run_fixture(samples: list[dict], theta: float):
    """Simulates the trigger over one fixture. Returns (fires, shocked_spans,
    inplay_seconds). fires: list of (t_fire, leg, pm_move). shocked_spans:
    list of (t_start, t_end)."""
    times = [s["ts_ms"] / 1000.0 for s in samples]
    fires: list[tuple[float, int, float]] = []
    spans: list[tuple[float, float]] = []
    inplay = 0.0

    shock_until = None      # active shock: (end_time_estimate resolved on the fly)
    shock_start = None
    fair_at_fire = None
    rearm_at = -1.0

    for i, s in enumerate(samples):
        t = times[i]
        if i > 0 and s.get("in_running") and samples[i - 1].get("in_running"):
            inplay += min(t - times[i - 1], 60.0)  # cap over gaps

        if shock_start is not None:
            # does the shock end here? fair caught up, or timed out
            move, _ = max_leg_move(s["fair"], fair_at_fire)
            if move >= CATCHUP_FRAC * theta or (t - shock_start) >= T_MAX:
                spans.append((shock_start, t))
                rearm_at = t + REFRACTORY
                shock_start = None
            continue

        if not s.get("in_running") or t < rearm_at:
            continue
        ref = ref_value(samples, times, i, REF_SECS)
        if ref is None:
            continue
        pm_move, leg = max_leg_move(s["pm"], ref["pm"])
        fair_move, _ = max_leg_move(s["fair"], ref["fair"])
        if pm_move >= theta and fair_move <= PHI and pm_spread_ok(s, leg):
            fires.append((t, leg, pm_move))
            shock_start = t
            fair_at_fire = list(s["fair"])

    if shock_start is not None:
        spans.append((shock_start, times[-1]))
    return fires, spans, inplay


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--data-dir", default="recordings/analytics", type=Path)
    ap.add_argument("--recordings-dir", default="recordings", type=Path)
    ap.add_argument("--out", default="scripts/analysis/output", type=Path)
    args = ap.parse_args()

    by_fixture = load_samples(args.data_dir)
    labels = labels_from_recordings(args.recordings_dir)
    today = datetime.now(timezone.utc).strftime("%Y-%m-%d")

    lines: list[str] = []
    w = lines.append
    w(f"# Venue-shock trigger backtest — {today}")
    w("")
    total = sum(len(v) for v in by_fixture.values())
    w(f"- joined samples: **{total:,}** across **{len(by_fixture)}** fixtures")
    w(f"- trigger: PM mid jump ≥ θ vs the sample ~{REF_SECS:.0f}s back, on any leg, "
      f"while our fair moved ≤ {PHI}; PM top-of-book spread ≤ {MAX_PM_SPREAD} on that leg")
    w(f"- shock ends when fair moves ≥ {CATCHUP_FRAC}·θ from its fire-time level or after {T_MAX:.0f}s; "
      f"{REFRACTORY:.0f}s refractory; false positive = no score change within {FP_WINDOW:.0f}s")
    w("")

    for theta in THETAS:
        covered, misses = [], []
        false_fires = 0
        fires_total = 0
        shocked_prot = shocked_false = 0.0
        inplay_total = 0.0
        detail: list[str] = []

        for fid, samples in sorted(by_fixture.items()):
            goals = score_changes(samples)
            fires, spans, inplay = run_fixture(samples, theta)
            inplay_total += inplay
            fires_total += len(fires)
            goal_times = [g[0] for g in goals]

            for t_fire, leg, move in fires:
                nxt = [g for g in goal_times if t_fire <= g <= t_fire + FP_WINDOW]
                if not nxt:
                    false_fires += 1

            for span_start, span_end in spans:
                protective = any(span_start <= g <= span_end + 5 for g in goal_times)
                if protective:
                    shocked_prot += span_end - span_start
                else:
                    shocked_false += span_end - span_start

            label = labels.get(fid, str(fid))
            for t_goal, desc in goals:
                prior = [t for t, _, _ in fires if t_goal - PRE_WINDOW <= t <= t_goal]
                if prior:
                    lead = t_goal - max(prior)
                    covered.append(lead)
                    detail.append(f"| {label} | {desc} | fired **{lead:.0f}s early** |")
                else:
                    misses.append((label, desc))
                    detail.append(f"| {label} | {desc} | missed |")

        n_goals = len(covered) + len(misses)
        w(f"## θ = {theta}")
        w("")
        w(f"- score-change events: **{n_goals}** · covered: **{len(covered)}** "
          f"({100.0 * len(covered) / n_goals if n_goals else 0:.0f}%) · "
          f"median early warning: **{statistics.median(covered):.0f}s**"
          if covered else
          f"- score-change events: **{n_goals}** · covered: **0**")
        w(f"- fires: {fires_total} · false: {false_fires} "
          f"({100.0 * false_fires / fires_total if fires_total else 0:.0f}%)")
        if inplay_total > 0:
            w(f"- in-play time shocked: {100.0 * (shocked_prot + shocked_false) / inplay_total:.1f}% "
              f"(protective {100.0 * shocked_prot / inplay_total:.1f}% / "
              f"false {100.0 * shocked_false / inplay_total:.1f}%)")
        w("")
        if theta == 0.08:  # per-goal detail once, for the headline threshold
            w("| fixture | score change | trigger |")
            w("|--|--|--|")
            lines.extend(detail)
            w("")

    w("*t=0 for each goal is when the sampled TxLINE score stat changed — the "
      "same (late) clock the engine itself lives on, so 'early' here is real "
      "protection time the engine would otherwise spend quoting stale.*")
    w("")

    report = "\n".join(lines)
    args.out.mkdir(parents=True, exist_ok=True)
    out_path = args.out / f"venue-shock-backtest-{today}.md"
    out_path.write_text(report)
    print(report)
    print(f"\nwritten: {out_path}")


if __name__ == "__main__":
    main()
