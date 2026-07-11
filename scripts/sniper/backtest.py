"""Runs the fee-aware detector over our recorded Polymarket top-of-book
samples: how many baskets would have fired, at what net profit, under the
real budget — the GO/NO-GO number for arming the sniper.

Honest caveats baked in:
- our recorded cadence is 2-6s, so windows shorter than one cycle are
  invisible here AND uncatchable live — symmetric, so the estimate is fair;
- a `latency` parameter drops opportunities gone by the time we'd act
  (approximated: opportunity must persist into the NEXT sample to count as
  caught with ~2s reaction);
- one basket per dislocation window (no double-dipping a persisting window
  — conservative; in reality top-of-book size may refill).

Usage: python3 scripts/sniper/backtest.py [--data-dir recordings/analytics]
"""

from __future__ import annotations

import argparse
import glob
import json
from collections import defaultdict
from pathlib import Path

from detector import BasketQuote, detect

MIN_NET_EDGE = 0.02
MAX_BASKET_USDC = 50.0


def load(data_dir: str):
    per_fix = defaultdict(list)
    for path in sorted(glob.glob(f"{data_dir}/pm-samples-*.ndjson")):
        with open(path) as f:
            for line in f:
                try:
                    s = json.loads(line)
                except json.JSONDecodeError:
                    continue
                tops = s.get("pm_top") or []
                if len(tops) != 3 or any(t is None for t in tops):
                    continue
                asks = tuple(t.get("ask") for t in tops)
                sizes = tuple(t.get("ask_size", 0.0) for t in tops)
                if any(a is None for a in asks):
                    continue
                per_fix[s["fixture_id"]].append((s["ts_ms"], asks, sizes, s.get("in_running")))
    for v in per_fix.values():
        v.sort()
    return per_fix


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--data-dir", default="recordings/analytics")
    ap.add_argument("--require-persistence", action=argparse.BooleanOptionalAction, default=True,
                    help="require an executable next snapshot (default: true)")
    args = ap.parse_args()

    per_fix = load(args.data_dir)
    catches = []
    for fid, samples in per_fix.items():
        in_window = False
        for i, (ts, asks, sizes, in_running) in enumerate(samples):
            opp = detect(BasketQuote(asks=asks, ask_sizes=sizes),
                         MIN_NET_EDGE, MAX_BASKET_USDC)
            if opp is None:
                in_window = False
                continue
            if in_window:
                continue
            in_window = True
            # Reaction-latency filter: we act ~1-2s after seeing it; require
            # the NEXT sample (2-6s later) to still show a net-positive
            # basket at the then-current asks — else assume we missed.
            if args.require_persistence:
                if i + 1 >= len(samples):
                    continue
                ts2, asks2, sizes2, _ = samples[i + 1]
                if ts2 - ts > 15_000:
                    continue
                opp2 = detect(BasketQuote(asks=asks2, ask_sizes=sizes2),
                              0.0, MAX_BASKET_USDC)
                if opp2 is None:
                    continue  # gone before we could realistically fill
                opp = opp2 if opp2.net_profit < opp.net_profit else opp
            catches.append((fid, ts, in_running, opp))

    print(f"fee-aware catches (edge≥{MIN_NET_EDGE*100:.0f}c, basket≤${MAX_BASKET_USDC:.0f}, "
          f"persistence-filtered): {len(catches)}")
    total = sum(o.net_profit for _, _, _, o in catches)
    for fid, ts, inr, o in catches:
        print(f"  fixture={fid} in_running={inr} {o}")
    print(f"TOTAL optimistic top-of-book profit: +{total:.2f} USDC over the recorded sample "
          f"(~2 weeks; not proof of fill under the venue's 1s sports delay)")


if __name__ == "__main__":
    main()
