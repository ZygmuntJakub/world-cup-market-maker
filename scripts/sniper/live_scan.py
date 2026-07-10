"""Live cross-market consistency scanner for Polymarket World Cup events.

Watches every market of a match complex (main 1X2, more-markets, exact
score, corners, halftime) at ~2s cadence and journals every relation
violation net of taker fees — plus near-misses for calibration. This is the
measurement pass that decides whether the $100 executor gets armed and on
which relation class.

Relations checked (all model-free, pure logic):
  BASKET     exhaustive partition: sum of best asks < 1 (3-way, halftime,
             exact-score when the family covers ~all probability mass)
  LADDER     over(t1) ⊇ over(t2) for t1<t2: violated when bid(t2) > ask(t1)
  ADVANCE    win90 ≤ advance ≤ win90 + draw (both directions, via NO leg)

Fee model: Sports taker, fee = shares · 0.05 · p · (1−p) per leg.

Usage:
  python3 live_scan.py --slugs fifwc-nor-eng-2026-07-11 fifwc-arg-che-2026-07-11 \
      [--out scan-journal.ndjson] [--interval 2.0] [--once]

Read-only: no keys, no orders. Runs anywhere with outbound HTTPS.
"""

from __future__ import annotations

import argparse
import itertools
import json
import re
import time
import urllib.request

GAMMA = "https://gamma-api.polymarket.com"
CLOB = "https://clob.polymarket.com"
UA = {"User-Agent": "Mozilla/5.0 (compatible; wcmm-scanner/1.0)", "Accept": "application/json"}
FEE_RATE = 0.05
SUB_EVENTS = ["", "-more-markets", "-exact-score", "-total-corners", "-halftime-result"]
NEAR_MISS = -0.01  # journal anything within 1c of profitability, for calibration


def fee(p: float) -> float:
    return FEE_RATE * p * (1.0 - p)


def http_json(url: str, payload=None):
    data = json.dumps(payload).encode() if payload is not None else None
    headers = dict(UA)
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=headers)
    with urllib.request.urlopen(req, timeout=15) as r:
        return json.loads(r.read())


# ── Discovery ─────────────────────────────────────────────────────────────────

def discover(base_slugs: list[str]):
    """Returns (markets, relations). markets: token_id -> meta. relations:
    list of dicts describing checks over token ids."""
    markets = {}          # YES token_id -> {question, event, no_token, neg_risk, tick}
    by_event = {}         # event slug -> [(question, token_id, outcome0)]
    for base in base_slugs:
        for suffix in SUB_EVENTS:
            slug = base + suffix
            try:
                events = http_json(f"{GAMMA}/events?slug={slug}")
            except Exception as e:
                print(f"discovery {slug}: {e}")
                continue
            if not events:
                continue
            legs = []
            for m in events[0].get("markets", []):
                if m.get("closed") or not m.get("active"):
                    continue
                try:
                    ids = json.loads(m["clobTokenIds"])
                    token, no_token = ids[0], (ids[1] if len(ids) > 1 else None)
                    outcome0 = json.loads(m.get("outcomes", '["Yes"]'))[0]
                except Exception:
                    continue
                q = m.get("question", "")
                markets[token] = {"question": q, "event": slug, "no_token": no_token,
                                  "neg_risk": bool(m.get("negRisk")),
                                  "tick": m.get("orderPriceMinTickSize", 0.01)}
                legs.append((q, token, outcome0))
            if legs:
                by_event[slug] = legs

    relations = []
    for slug, legs in by_event.items():
        # exhaustive partitions: main (3), halftime (3), exact-score (many)
        if slug.endswith(("-halftime-result",)) or not any(slug.endswith(s) for s in SUB_EVENTS[1:]):
            if len(legs) == 3:
                relations.append({"kind": "BASKET", "event": slug, "tokens": [t for _, t, _ in legs]})
        if slug.endswith("-exact-score") and len(legs) >= 5:
            relations.append({"kind": "BASKET", "event": slug, "tokens": [t for _, t, _ in legs],
                              "mass_check": True})

        # ── Ladder families: same question with only the numeric threshold
        # changing, positively-oriented outcome (Yes/Over/team side).
        # "O/U 2.5", "1st Half O/U 1.5", "Norway O/U 0.5", "Spread: X (-1.5)".
        families: dict[str, list] = {}
        for q, t, o0 in legs:
            if o0 not in ("Yes", "Over"):
                continue  # unknown orientation — skip rather than guess
            m = re.search(r"(\d+(?:\.5))", q)
            if not m:
                continue
            threshold = float(m.group(1))
            family = q[:m.start()] + "#" + q[m.end():]
            families.setdefault(family, []).append((threshold, t, q))
        for family, rungs in families.items():
            if len(rungs) < 2:
                continue
            rungs.sort()
            # For every family here, a HIGHER threshold is a SUBSET event
            # (over 3.5 ⊂ over 2.5; spread -2.5 ⊂ spread -1.5), so
            # P(higher) ≤ P(lower) must hold rung to rung.
            for (t1, tok1, q1), (t2, tok2, q2) in zip(rungs, rungs[1:]):
                if t1 < t2:
                    relations.append({"kind": "LADDER", "event": slug,
                                      "lo": tok1, "hi": tok2, "lo_q": q1, "hi_q": q2})

        def find(needle: str, exclude: str | None = None):
            for q, t, _ in legs:
                ql = q.lower()
                if needle in ql and (exclude is None or exclude not in ql):
                    return t, q
            return None

        if slug.endswith("-more-markets"):
            main = by_event.get(slug.removesuffix("-more-markets"), [])
            draw_main = next((t for q, t, _ in main if "draw" in q.lower()), None)

            # ── ET ⟺ draw-in-90 equality (knockout): the crown jewel — two
            # separate books that must trade at the SAME price.
            et = find("extra time")
            if et and draw_main:
                relations.append({"kind": "EQUALITY", "event": slug,
                                  "a": et[0], "b": draw_main,
                                  "desc": "P(extra time) == P(draw in 90')"})
            # ── pens ⟹ ET, pens ⟹ draw
            pens = find("penalty shootout")
            if pens and et:
                relations.append({"kind": "IMPLIES", "event": slug,
                                  "sub": pens[0], "sup": et[0],
                                  "desc": "shootout ⟹ extra time"})
            # ── BTTS ⟹ over 1.5 goals
            btts = find("both teams to score", exclude="half")
            ou15 = next((t for q, t, _ in legs if re.search(r":\s*O/U 1\.5$", q)), None)
            if btts and ou15:
                relations.append({"kind": "IMPLIES", "event": slug,
                                  "sub": btts[0], "sup": ou15,
                                  "desc": "BTTS ⟹ over 1.5"})
            # ── half total ⟹ full total, team total ⟹ match total (same rung)
            for q, t, o0 in legs:
                if o0 not in ("Yes", "Over"):
                    continue
                m = re.match(r"^(.*): (?:1st|2nd) Half O/U (\d+\.5)$", q)
                if m:
                    full = next((t2 for q2, t2, _ in legs
                                 if q2 == f"{m.group(1)}: O/U {m.group(2)}"), None)
                    if full:
                        relations.append({"kind": "IMPLIES", "event": slug,
                                          "sub": t, "sup": full,
                                          "desc": f"half O/U {m.group(2)} ⟹ full"})
            # ── advance bounds via main 1X2
            adv = find("team to advance")
            if adv and len(main) == 3 and draw_main:
                first_team = adv[1].split(" vs")[0].strip()
                win_t = next((t for q, t, _ in main
                              if "draw" not in q.lower() and first_team.lower() in q.lower()), None)
                if win_t:
                    relations.append({"kind": "ADVANCE", "event": slug,
                                      "adv": adv[0], "win": win_t, "draw": draw_main,
                                      "team": first_team})
    return markets, relations


# ── Books ─────────────────────────────────────────────────────────────────────

def fetch_books(token_ids: list[str]):
    """token_id -> (bid, ask, bid_usdc, ask_usdc) best levels."""
    out = {}
    for chunk_start in range(0, len(token_ids), 20):
        chunk = token_ids[chunk_start:chunk_start + 20]
        try:
            books = http_json(f"{CLOB}/books", [{"token_id": t} for t in chunk])
        except Exception as e:
            print(f"books fetch: {e}")
            continue
        for b in books:
            tid = b.get("asset_id")
            bids = b.get("bids") or []
            asks = b.get("asks") or []
            best_bid = max(bids, key=lambda l: float(l["price"]), default=None)
            best_ask = min(asks, key=lambda l: float(l["price"]), default=None)
            if best_bid and best_ask:
                bp, ap = float(best_bid["price"]), float(best_ask["price"])
                out[tid] = (bp, ap,
                            float(best_bid["size"]) * bp,
                            float(best_ask["size"]) * ap)
    return out


# ── Relation evaluation ───────────────────────────────────────────────────────

def evaluate(relations, books):
    """Yields violation/near-miss records."""
    for r in relations:
        if r["kind"] == "BASKET":
            quotes = [books.get(t) for t in r["tokens"]]
            if any(q is None for q in quotes):
                continue
            asks = [q[1] for q in quotes]
            if any(a <= 0 or a >= 1 for a in asks):
                continue
            if r.get("mass_check"):
                mids = sum((q[0] + q[1]) / 2 for q in quotes)
                if not 0.9 <= mids <= 1.1:
                    continue
            edge = 1.0 - sum(asks) - sum(fee(a) for a in asks)
            if edge > NEAR_MISS:
                yield {"kind": "BASKET", "event": r["event"], "edge": edge,
                       "sum_ask": sum(asks), "n_legs": len(asks),
                       "min_ask_usdc": min(q[3] for q in quotes),
                       "legs": [[t, "BUY_YES", q[1]] for t, q in zip(r["tokens"], quotes)]}
        elif r["kind"] == "LADDER":
            lo, hi = books.get(r["lo"]), books.get(r["hi"])
            if not lo or not hi:
                continue
            # violated when bid(hi threshold) > ask(lo threshold)
            edge = 1.0 - (lo[1] + (1 - hi[0])) - fee(lo[1]) - fee(1 - hi[0])
            if edge > NEAR_MISS:
                yield {"kind": "LADDER", "event": r["event"], "edge": edge,
                       "lo_q": r["lo_q"], "hi_q": r["hi_q"],
                       "lo_ask": lo[1], "hi_bid": hi[0],
                       "usdc": min(lo[3], hi[2]),
                       "legs": [[r["lo"], "BUY_YES", lo[1]], [r["hi"], "BUY_NO", hi[0]]]}
        elif r["kind"] == "EQUALITY":
            a, b = books.get(r["a"]), books.get(r["b"])
            if not a or not b:
                continue
            # a == b: profitable both ways when one side's bid clears the
            # other's ask plus fees (buy cheap YES + buy NO of the rich one).
            e1 = b[0] - a[1] - fee(a[1]) - fee(1 - b[0])   # buy a, sell b
            e2 = a[0] - b[1] - fee(b[1]) - fee(1 - a[0])   # buy b, sell a
            for tag, e, legs in [
                ("buy-a-sell-b", e1, [[r["a"], "BUY_YES", a[1]], [r["b"], "BUY_NO", b[0]]]),
                ("buy-b-sell-a", e2, [[r["b"], "BUY_YES", b[1]], [r["a"], "BUY_NO", a[0]]]),
            ]:
                if e > NEAR_MISS:
                    yield {"kind": "EQUALITY", "event": r["event"], "edge": e,
                           "dir": tag, "desc": r["desc"],
                           "a": (a[0], a[1]), "b": (b[0], b[1]), "legs": legs}
        elif r["kind"] == "IMPLIES":
            sub, sup = books.get(r["sub"]), books.get(r["sup"])
            if not sub or not sup:
                continue
            # sub ⟹ sup, so P(sub) ≤ P(sup): violated when bid(sub) > ask(sup)
            e = sub[0] - sup[1] - fee(sup[1]) - fee(1 - sub[0])
            if e > NEAR_MISS:
                yield {"kind": "IMPLIES", "event": r["event"], "edge": e,
                       "desc": r["desc"], "sub": (sub[0], sub[1]), "sup": (sup[0], sup[1]),
                       "legs": [[r["sup"], "BUY_YES", sup[1]], [r["sub"], "BUY_NO", sub[0]]]}
        elif r["kind"] == "ADVANCE":
            adv, win, draw = books.get(r["adv"]), books.get(r["win"]), books.get(r["draw"])
            if not adv or not win or not draw:
                continue
            # advance >= win90: buy advance + NO(win)
            e1 = 1.0 - (adv[1] + (1 - win[0])) - fee(adv[1]) - fee(1 - win[0])
            # advance <= win90+draw: buy win + draw + NO(advance), payoff >= 1
            cost2 = win[1] + draw[1] + (1 - adv[0])
            e2 = 1.0 - cost2 - fee(win[1]) - fee(draw[1]) - fee(1 - adv[0])
            for tag, e, legs in [
                ("adv>=win", e1, [[r["adv"], "BUY_YES", adv[1]], [r["win"], "BUY_NO", win[0]]]),
                ("adv<=win+draw", e2, [[r["win"], "BUY_YES", win[1]], [r["draw"], "BUY_YES", draw[1]],
                                       [r["adv"], "BUY_NO", adv[0]]]),
            ]:
                if e > NEAR_MISS:
                    yield {"kind": "ADVANCE", "event": r["event"], "edge": e,
                           "bound": tag, "team": r["team"], "legs": legs}


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--slugs", nargs="+", required=True)
    ap.add_argument("--out", default="scan-journal.ndjson")
    ap.add_argument("--interval", type=float, default=2.0)
    ap.add_argument("--once", action="store_true")
    args = ap.parse_args()

    markets, relations = discover(args.slugs)
    kinds = {}
    for r in relations:
        kinds[r["kind"]] = kinds.get(r["kind"], 0) + 1
    print(f"watching {len(markets)} markets, {len(relations)} relations: {kinds}")

    tokens = list(markets)
    n_cycles = 0
    n_hits = 0
    with open(args.out, "a") as journal:
        while True:
            t0 = time.time()
            books = fetch_books(tokens)
            now_ms = int(time.time() * 1000)
            for hit in evaluate(relations, books):
                hit["ts_ms"] = now_ms
                journal.write(json.dumps(hit) + "\n")
                journal.flush()
                if hit["edge"] > 0:
                    n_hits += 1
                    print(f"VIOLATION +{hit['edge']*100:.1f}c {hit['kind']} {hit['event']}")
            n_cycles += 1
            if n_cycles % 60 == 0:
                print(f"[{n_cycles} cycles] books={len(books)}/{len(tokens)} "
                      f"violations so far={n_hits}")
            if args.once:
                break
            time.sleep(max(0.0, args.interval - (time.time() - t0)))


if __name__ == "__main__":
    main()
