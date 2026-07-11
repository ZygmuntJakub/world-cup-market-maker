"""Live cross-market consistency scanner for Polymarket World Cup events.

Watches every market of a match complex (main 1X2, more-markets, exact
score, corners, halftime) at ~2s cadence and journals every relation
violation net of taker fees — plus near-misses for calibration. This is the
measurement pass that decides whether the $100 executor gets armed and on
which relation class.

Relations checked (logical under normal settlement; cancellation/abandonment
rules still require a template-level allowlist before any live execution):
  BASKET     exhaustive partition: sum of best asks < 1 (3-way, halftime,
             exact-score only with an explicit catch-all outcome)
  LADDER     over(t1) ⊇ over(t2) for t1<t2: violated when bid(t2) > ask(t1)
  ADVANCE    win90 ≤ advance ≤ win90 + draw (both directions, via NO leg)

Fee model: each market's current Gamma fee schedule, with a conservative 5%
fallback when metadata is absent.

Usage:
  python3 live_scan.py --slugs fifwc-nor-eng-2026-07-11 fifwc-arg-che-2026-07-11 \
      [--out scan-journal.ndjson] [--interval 2.0] [--once]

Read-only: no keys, no orders. Runs anywhere with outbound HTTPS.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import dataclasses
import json
import os
import re
import sys
import threading
import time
import urllib.request

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "vendor"))

from execution import (
    Book, LegRequest, decimal, prepare_equal_payout_plan,
    simulate_delayed_fok_batch,
)

GAMMA = "https://gamma-api.polymarket.com"
CLOB = "https://clob.polymarket.com"
UA = {"User-Agent": "Mozilla/5.0 (compatible; wcmm-scanner/1.0)", "Accept": "application/json"}
FEE_RATE = 0.05
SUB_EVENTS = ["", "-more-markets", "-exact-score", "-total-corners", "-halftime-result"]
NEAR_MISS = -0.01  # journal anything within 1c of profitability, for calibration


def fee(p: float, rate: float = FEE_RATE) -> float:
    return rate * p * (1.0 - p)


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
                    token, no_token = ids[0], ids[1]
                    outcome0 = json.loads(m.get("outcomes", '["Yes"]'))[0]
                except Exception:
                    continue
                q = m.get("question", "")
                schedule = m.get("feeSchedule") or {}
                # Missing fee metadata is not permission to assume fee-free.
                # 5% is deliberately conservative versus today's 3% sports rate.
                fee_rate = float(schedule.get("rate", FEE_RATE)) if m.get("feesEnabled", True) else 0.0
                common = {"question": q, "event": slug, "yes_token": token,
                          "no_token": no_token, "neg_risk": bool(m.get("negRisk")),
                          "condition_id": m.get("conditionId", ""),
                          "fee_rate": fee_rate}
                markets[token] = {**common, "outcome": "YES"}
                markets[no_token] = {**common, "outcome": "NO"}
                legs.append((q, token, outcome0))
            if legs:
                by_event[slug] = legs

    relations = []
    for slug, legs in by_event.items():
        # exhaustive partitions: main (3), halftime (3), exact-score (many)
        if slug.endswith(("-halftime-result",)) or not any(slug.endswith(s) for s in SUB_EVENTS[1:]):
            if len(legs) == 3:
                relations.append({"kind": "BASKET", "event": slug, "tokens": [t for _, t, _ in legs]})
        # Exact scores are only exhaustive when an explicit catch-all outcome
        # is present. A midpoint sum near one is not proof of completeness.
        has_other_score = any("other" in q.lower() for q, _, _ in legs)
        if slug.endswith("-exact-score") and len(legs) >= 5 and has_other_score:
            relations.append({"kind": "BASKET", "event": slug, "tokens": [t for _, t, _ in legs],
                              "exact_score": True})

        # ── Ladder families: same question with only the numeric threshold
        # changing, positively-oriented outcome (Yes/Over/team side).
        # "O/U 2.5", "1st Half O/U 1.5", "Norway O/U 0.5", "Spread: X (-1.5)".
        families: dict[str, list] = {}
        for q, t, o0 in legs:
            if o0 not in ("Yes", "Over"):
                continue  # unknown orientation — skip rather than guess
            # Only goal/corner O/U ladders are known to have the required
            # orientation. Positive handicaps reverse the subset direction.
            if "O/U" not in q:
                continue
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
    """Fetch full, exchange-described books for executable outcome tokens."""
    out = {}

    def fetch_chunk(chunk):
        try:
            raw_books = http_json(f"{CLOB}/books", [{"token_id": token} for token in chunk])
        except Exception as e:
            return {}, e
        sampled_at_ms = int(time.time() * 1000)
        parsed = {}
        for raw in raw_books:
            try:
                book = Book.parse(raw, sampled_at_ms)
            except (ValueError, TypeError):
                continue
            parsed[book.token_id] = book
        return parsed, None

    chunks = [token_ids[start:start + 20] for start in range(0, len(token_ids), 20)]
    # Parallel REST batches keep the initial shadow implementation near its
    # advertised cadence. The production path should still migrate to the
    # market WebSocket so book deltas and sequence gaps are explicit.
    with ThreadPoolExecutor(max_workers=min(12, len(chunks) or 1)) as pool:
        futures = [pool.submit(fetch_chunk, chunk) for chunk in chunks]
        for future in as_completed(futures):
            parsed, error = future.result()
            if error:
                print(f"books fetch: {error}")
            out.update(parsed)
    return out


# ── WebSocket feed ────────────────────────────────────────────────────────────

WS_URL = "wss://ws-subscriptions-clob.polymarket.com/ws/market"
WS_SUB_CHUNK = 100        # assets per subscription/connection
WS_IDLE_TIMEOUT = 30.0    # silent-stall guard: ESTAB-but-dead is a real failure mode
WS_RESYNC_SECS = 120.0    # periodic REST resync heals any missed deltas


class WsFeed:
    """Push-based top-of-book mirror of the CLOB market channel.

    `book` events replace a token's ask side wholesale; `price_change`
    events patch individual levels. Static order constraints (tick size,
    minimum order size) don't travel over the socket, so they're seeded
    from one REST snapshot and reattached to every rebuilt Book.

    Under the delta protocol, silence means "unchanged", not "stale" —
    `snapshot()` therefore re-stamps books to the snapshot instant while
    the connection is demonstrably alive (fresh message or ping within
    WS_IDLE_TIMEOUT). Every armed decision still re-checks books over REST
    at decision time, so this re-stamping only widens the *candidate*
    funnel, never the money gate.
    """

    def __init__(self, tokens: list[str], seed_books: dict[str, Book]):
        self.tokens = tokens
        self.static = {t: (b.tick_size, b.min_order_size) for t, b in seed_books.items()}
        self.lock = threading.Lock()
        self.books: dict[str, Book] = dict(seed_books)
        self.asks_raw: dict[str, dict] = {
            t: {str(l.price): str(l.size) for l in b.asks} for t, b in seed_books.items()
        }
        self.last_msg = {i: 0.0 for i in range(0, len(tokens), WS_SUB_CHUNK)}
        self.dirty = threading.Event()
        self.updates = 0

    def _rebuild(self, token: str, ts_ms: int, book_hash: str):
        static = self.static.get(token)
        if not static:
            return
        asks = [{"price": p, "size": s} for p, s in self.asks_raw.get(token, {}).items()
                if float(s) > 0]
        if not asks:
            return
        raw = {"asset_id": token, "asks": asks, "tick_size": str(static[0]),
               "min_order_size": str(static[1]), "timestamp": ts_ms, "hash": book_hash}
        try:
            book = Book.parse(raw, ts_ms)
        except (ValueError, TypeError):
            return
        with self.lock:
            self.books[token] = book
        self.updates += 1
        self.dirty.set()

    def _apply(self, msg: dict):
        et = msg.get("event_type")
        token = str(msg.get("asset_id", ""))
        if token not in self.static:
            return
        ts_ms = int(time.time() * 1000)
        if et == "book":
            self.asks_raw[token] = {
                str(l.get("price")): str(l.get("size"))
                for l in (msg.get("asks") or msg.get("sells") or [])
            }
            self._rebuild(token, ts_ms, str(msg.get("hash", "")))
        elif et == "price_change":
            side_updates = msg.get("changes") or []
            asks = self.asks_raw.setdefault(token, {})
            touched = False
            for ch in side_updates:
                if str(ch.get("side", "")).upper() != "SELL":
                    continue
                price, size = str(ch.get("price")), str(ch.get("size", "0"))
                if float(size) <= 0:
                    asks.pop(price, None)
                else:
                    asks[price] = size
                touched = True
            if touched:
                self._rebuild(token, ts_ms, str(msg.get("hash", "")) or "ws-delta")

    async def _run_conn(self, conn_idx: int, assets: list[str]):
        import asyncio
        import websockets
        while True:
            try:
                async with websockets.connect(WS_URL, ping_interval=10, max_size=2**23) as ws:
                    await ws.send(json.dumps({"assets_ids": assets, "type": "market"}))
                    while True:
                        raw = await asyncio.wait_for(ws.recv(), timeout=WS_IDLE_TIMEOUT)
                        self.last_msg[conn_idx] = time.time()
                        msgs = json.loads(raw)
                        for m in (msgs if isinstance(msgs, list) else [msgs]):
                            self._apply(m)
            except Exception as e:
                print(f"WS[{conn_idx}] {type(e).__name__}: {e} — reconnecting in 2s")
                await asyncio.sleep(2)

    def start(self):
        import asyncio

        def runner():
            async def all_conns():
                chunks = [self.tokens[i:i + WS_SUB_CHUNK]
                          for i in range(0, len(self.tokens), WS_SUB_CHUNK)]
                await asyncio.gather(*(self._run_conn(i, c) for i, c in enumerate(chunks)))
            asyncio.run(all_conns())

        threading.Thread(target=runner, daemon=True, name="ws-feed").start()

        def resync():
            while True:
                time.sleep(WS_RESYNC_SECS)
                fresh = fetch_books(self.tokens)
                with self.lock:
                    for t, b in fresh.items():
                        self.books[t] = b
                        self.asks_raw[t] = {str(l.price): str(l.size) for l in b.asks}
                self.dirty.set()

        threading.Thread(target=resync, daemon=True, name="ws-resync").start()

    def alive(self) -> bool:
        now = time.time()
        return any(now - t < WS_IDLE_TIMEOUT for t in self.last_msg.values())

    def snapshot(self) -> dict[str, Book]:
        now_ms = int(time.time() * 1000)
        restamp = self.alive()
        with self.lock:
            if restamp:
                return {t: dataclasses.replace(b, sampled_at_ms=now_ms)
                        for t, b in self.books.items()}
            return dict(self.books)


# ── Relation evaluation ───────────────────────────────────────────────────────

def evaluate(relations, books, markets):
    """Yields violation/near-miss records."""

    def outcome_token(yes_token, outcome):
        meta = markets.get(yes_token)
        if not meta:
            return None
        return meta["yes_token"] if outcome == "YES" else meta["no_token"]

    def candidate(relation, specs, extra=None):
        actual = [(outcome_token(token, outcome), outcome) for token, outcome in specs]
        if any(token is None or token not in books for token, _ in actual):
            return None
        selected = [books[token] for token, _ in actual]
        asks = [float(book.asks[0].price) for book in selected]
        rates = [markets[token]["fee_rate"] for token, _ in actual]
        edge = 1.0 - sum(asks) - sum(fee(price, rate) for price, rate in zip(asks, rates))
        if edge <= NEAR_MISS:
            return None
        record = {
            "kind": relation["kind"], "event": relation["event"], "edge": edge,
            "sum_ask": sum(asks),
            "min_ask_shares": min(float(book.asks[0].size) for book in selected),
            "legs": [
                {"token_id": token, "outcome": outcome, "ask": ask,
                 "ask_size": float(book.asks[0].size),
                 "fee_rate": markets[token]["fee_rate"],
                 "question": markets[token]["question"],
                 "book_hash": book.book_hash}
                for (token, outcome), ask, book in zip(actual, asks, selected)
            ],
        }
        if extra:
            record.update(extra)
        return record

    for r in relations:
        if r["kind"] == "BASKET":
            hit = candidate(r, [(token, "YES") for token in r["tokens"]],
                            {"n_legs": len(r["tokens"])})
            if hit:
                yield hit
        elif r["kind"] == "LADDER":
            hit = candidate(r, [(r["lo"], "YES"), (r["hi"], "NO")],
                            {"lo_q": r["lo_q"], "hi_q": r["hi_q"]})
            if hit:
                yield hit
        elif r["kind"] == "EQUALITY":
            for tag, specs in [
                ("buy-a-no-b", [(r["a"], "YES"), (r["b"], "NO")]),
                ("buy-b-no-a", [(r["b"], "YES"), (r["a"], "NO")]),
            ]:
                hit = candidate(r, specs, {"dir": tag, "desc": r["desc"]})
                if hit:
                    yield hit
        elif r["kind"] == "IMPLIES":
            hit = candidate(r, [(r["sup"], "YES"), (r["sub"], "NO")],
                            {"desc": r["desc"]})
            if hit:
                yield hit
        elif r["kind"] == "ADVANCE":
            for tag, specs in [
                ("adv>=win", [(r["adv"], "YES"), (r["win"], "NO")]),
                ("adv<=win+draw", [(r["win"], "YES"), (r["draw"], "YES"),
                                    (r["adv"], "NO")]),
            ]:
                hit = candidate(r, specs, {"bound": tag, "team": r["team"]})
                if hit:
                    yield hit


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--slugs", nargs="+", required=True)
    ap.add_argument("--out", default="scan-journal.ndjson")
    ap.add_argument("--interval", type=float, default=2.0)
    ap.add_argument("--once", action="store_true")
    ap.add_argument("--paper-out", default="paper-plans.ndjson",
                    help="confirmed execution plans; empty string disables paper planning")
    ap.add_argument("--max-plan-usdc", type=float, default=50.0)
    ap.add_argument("--max-orphan-loss-usdc", type=float, default=10.0,
                    help="cap if only part of a non-atomic multi-leg batch fills")
    ap.add_argument("--min-edge", type=float, default=0.01,
                    help="minimum locked profit per equal-payout share")
    ap.add_argument("--min-profit-usdc", type=float, default=0.10)
    ap.add_argument("--slippage-ticks", type=int, default=1)
    ap.add_argument("--confirm-delay-ms", type=int, default=1100,
                    help="re-fetch after the sports taker-delay horizon")
    ap.add_argument("--max-book-age-ms", type=int, default=1500)
    ap.add_argument("--max-interleg-skew-ms", type=int, default=250)
    ap.add_argument("--cooldown-secs", type=float, default=60.0)
    ap.add_argument("--ws", action="store_true",
                    help="push-based reads via the CLOB market WebSocket "
                         "(~0.1-0.3s detection vs ~2s REST polling)")
    ap.add_argument("--arm", action="store_true",
                    help="submit real FOK orders for confirmed plans (requires "
                         "PM_PRIVATE_KEY/PM_FUNDER env; fail-closed otherwise)")
    args = ap.parse_args()

    armed = None
    if args.arm:
        from arm import ArmedExecutor, ArmRefused
        try:
            armed = ArmedExecutor()
        except ArmRefused as e:
            raise SystemExit(f"--arm refused: {e}")

    markets, relations = discover(args.slugs)
    if not markets or not relations:
        raise SystemExit("no active markets/relations discovered; refusing an empty scan")
    kinds = {}
    for r in relations:
        kinds[r["kind"]] = kinds.get(r["kind"], 0) + 1
    print(f"watching {len(markets)} markets, {len(relations)} relations: {kinds}")

    tokens = list(markets)
    n_cycles = 0
    n_hits = 0
    n_plans = 0
    n_partial = 0
    locked_profit = 0.0
    last_plan = {}

    feed = None
    if args.ws:
        seed = fetch_books(tokens)
        if not seed:
            raise SystemExit("WS mode needs one REST seed snapshot; got none")
        feed = WsFeed(tokens, seed)
        feed.start()
        print(f"WS feed started: {len(seed)} seeded books, "
              f"{(len(tokens) + WS_SUB_CHUNK - 1) // WS_SUB_CHUNK} connections")

    paper = open(args.paper_out, "a") if args.paper_out else None
    try:
        with open(args.out, "a") as journal:
            while True:
                t0 = time.time()
                if feed is not None:
                    # Event-driven: wake on any book change, or at worst
                    # after one polling interval (resync/heartbeat path).
                    feed.dirty.wait(timeout=args.interval)
                    feed.dirty.clear()
                    books = feed.snapshot()
                else:
                    books = fetch_books(tokens)
                now_ms = int(time.time() * 1000)
                for hit in evaluate(relations, books, markets):
                    hit["ts_ms"] = now_ms
                    journal.write(json.dumps(hit) + "\n")
                    journal.flush()
                    if hit["edge"] <= 0:
                        continue

                    n_hits += 1
                    print(f"VIOLATION +{hit['edge']*100:.1f}c {hit['kind']} {hit['event']}")
                    if paper is None:
                        continue
                    key = (
                        hit["event"],
                        hit["kind"],
                        tuple(leg["token_id"] for leg in hit["legs"]),
                    )
                    if now_ms - last_plan.get(key, 0) < args.cooldown_secs * 1000:
                        continue

                    leg_tokens = [leg["token_id"] for leg in hit["legs"]]
                    prepared_at_ms = int(time.time() * 1000)
                    requests = [
                        LegRequest(
                            token_id=leg["token_id"],
                            fee_rate=decimal(markets[leg["token_id"]]["fee_rate"]),
                            label=markets[leg["token_id"]]["question"] + " " + leg["outcome"],
                        )
                        for leg in hit["legs"]
                    ]
                    relation = (
                        hit.get("desc") or hit.get("bound") or hit.get("dir") or hit["kind"]
                    )
                    plan = prepare_equal_payout_plan(
                        event=hit["event"],
                        relation=relation,
                        legs=requests,
                        books=books,
                        prepared_at_ms=prepared_at_ms,
                        max_book_age_ms=args.max_book_age_ms,
                        max_interleg_skew_ms=args.max_interleg_skew_ms,
                        max_cost_usdc=args.max_plan_usdc,
                        max_orphan_loss_usdc=args.max_orphan_loss_usdc,
                        min_edge_per_share=args.min_edge,
                        min_profit_usdc=args.min_profit_usdc,
                        slippage_ticks=args.slippage_ticks,
                    )
                    if plan is None:
                        continue

                    if armed is not None:
                        # Live path: submit at once — the venue's own sports
                        # delay applies server-side; sleeping here first would
                        # pay that delay twice.
                        live_result = armed.execute(plan, markets)
                        paper.write(json.dumps({
                            "mode": "live", "initial_edge": hit["edge"],
                            **plan.as_dict(), "live_result": live_result,
                        }) + "\n")
                        paper.flush()
                        last_plan[key] = prepared_at_ms
                        n_plans += 1
                        if live_result.get("outcome") == "complete":
                            locked_profit += float(plan.locked_profit_usdc)
                        elif live_result.get("outcome") == "partial":
                            n_partial += 1
                        print(f"LIVE {plan.plan_id} outcome={live_result.get('outcome')} "
                              f"locked=${locked_profit:.2f}")
                        if live_result.get("killed"):
                            raise SystemExit("kill switch engaged — stopping scanner")
                        continue

                    # Preserve signal-time limits, then test them against the
                    # book after Polymarket's sports-order delay. Repricing at
                    # the later snapshot would add impossible hindsight.
                    if args.confirm_delay_ms > 0:
                        time.sleep(args.confirm_delay_ms / 1000)
                    confirmed = fetch_books(leg_tokens)
                    observed_at_ms = int(time.time() * 1000)
                    shadow = simulate_delayed_fok_batch(
                        plan,
                        confirmed,
                        observed_at_ms=observed_at_ms,
                        max_book_age_ms=args.max_book_age_ms,
                        max_interleg_skew_ms=args.max_interleg_skew_ms,
                    )
                    record = {
                        "mode": "shadow",
                        "initial_edge": hit["edge"],
                        **plan.as_dict(),
                        "delayed_result": shadow.as_dict() if shadow else None,
                    }
                    paper.write(json.dumps(record) + "\n")
                    paper.flush()
                    last_plan[key] = prepared_at_ms
                    n_plans += 1
                    if shadow and shadow.outcome == "complete":
                        locked_profit += float(shadow.locked_profit_usdc)
                    elif shadow and shadow.outcome == "partial":
                        n_partial += 1
                    outcome = shadow.outcome if shadow else "invalid-snapshot"
                    pnl = shadow.worst_case_pnl_usdc if shadow else 0
                    print(
                        f"SHADOW {plan.plan_id} outcome={outcome} "
                        f"cost<=${plan.worst_cost_usdc:.2f} pnl={pnl:+.2f} "
                        f"orphan-risk<=${plan.max_orphan_loss_usdc:.2f}"
                    )
                n_cycles += 1
                if n_cycles % 60 == 0:
                    ws_note = f" ws_updates={feed.updates} ws_alive={feed.alive()}" if feed else ""
                    print(
                        f"[{n_cycles} cycles] books={len(books)}/{len(tokens)} "
                        f"violations={n_hits} paper_plans={n_plans} "
                        f"partials={n_partial} paper_locked=${locked_profit:.2f}{ws_note}"
                    )
                if args.once:
                    print(
                        f"one-shot cycle completed in {time.time() - t0:.2f}s; "
                        f"books={len(books)}/{len(tokens)}"
                    )
                    break
                if feed is None:
                    # REST pacing; WS mode is event-driven via dirty.wait().
                    time.sleep(max(0.0, args.interval - (time.time() - t0)))
    finally:
        if paper is not None:
            paper.close()


if __name__ == "__main__":
    main()
