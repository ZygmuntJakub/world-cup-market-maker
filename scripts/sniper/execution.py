"""Execution-aware planning for logically hedged Polymarket baskets.

The planner never assumes that a top-of-book quote is fillable for the whole
trade.  It walks every ask level, uses the market's own minimum order size and
tick size, prices fees conservatively, and evaluates the order at its FOK limit
price (not at the optimistic displayed average).

Multi-market batches are not atomic on Polymarket.  ``max_orphan_loss_usdc``
therefore caps the worst amount that can be stranded if only some legs fill.
This module prepares plans only; signing/submission and post-trade reconciliation
must remain a separate, fail-closed adapter.
"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime
from decimal import Decimal, InvalidOperation, ROUND_CEILING
import hashlib
from typing import Iterable


D = Decimal
FIVE_DP = D("0.00001")


def decimal(value) -> Decimal:
    """Decimal conversion that rejects NaN/infinity and binary-float noise."""
    try:
        out = D(str(value))
    except (InvalidOperation, ValueError, TypeError) as exc:
        raise ValueError(f"invalid decimal: {value!r}") from exc
    if not out.is_finite():
        raise ValueError(f"non-finite decimal: {value!r}")
    return out


@dataclass(frozen=True)
class Level:
    price: Decimal
    size: Decimal

    @classmethod
    def parse(cls, price, size) -> "Level":
        p, s = decimal(price), decimal(size)
        if not D("0") < p < D("1") or s <= 0:
            raise ValueError(f"invalid level: price={p} size={s}")
        return cls(p, s)


@dataclass(frozen=True)
class Book:
    token_id: str
    asks: tuple[Level, ...]
    tick_size: Decimal
    min_order_size: Decimal
    sampled_at_ms: int
    book_hash: str = ""

    @classmethod
    def parse(cls, raw: dict, sampled_at_ms: int) -> "Book":
        token_id = str(raw.get("asset_id", ""))
        if not token_id.isdigit():
            raise ValueError("book has invalid token id")
        tick = decimal(raw.get("tick_size"))
        if tick not in {D("0.1"), D("0.01"), D("0.0025"), D("0.001"), D("0.0001")}:
            raise ValueError(f"invalid tick size: {tick}")
        minimum = decimal(raw.get("min_order_size"))
        if minimum <= 0:
            raise ValueError(f"invalid minimum order size: {minimum}")
        levels = []
        for level in raw.get("asks") or []:
            try:
                levels.append(Level.parse(level.get("price"), level.get("size")))
            except ValueError:
                continue
        levels.sort(key=lambda level: level.price)
        if not levels:
            raise ValueError("book has no valid asks")
        exchange_timestamp = _timestamp_ms(raw.get("timestamp"), sampled_at_ms)
        return cls(token_id, tuple(levels), tick, minimum, exchange_timestamp,
                   str(raw.get("hash", "")))

    @property
    def depth(self) -> Decimal:
        return sum((level.size for level in self.asks), D("0"))

    def worst_ask_for(self, shares: Decimal) -> Decimal | None:
        remaining = shares
        for level in self.asks:
            remaining -= min(remaining, level.size)
            if remaining <= 0:
                return level.price
        return None

    def cumulative_sizes(self) -> Iterable[Decimal]:
        total = D("0")
        for level in self.asks:
            total += level.size
            yield total


@dataclass(frozen=True)
class LegRequest:
    token_id: str
    fee_rate: Decimal
    label: str = ""


@dataclass(frozen=True)
class PlannedLeg:
    token_id: str
    label: str
    shares: Decimal
    limit_price: Decimal
    fee_rate: Decimal
    tick_size: Decimal
    min_order_size: Decimal
    book_hash: str

    @property
    def worst_cost(self) -> Decimal:
        return self.shares * self.limit_price


@dataclass(frozen=True)
class ExecutionPlan:
    plan_id: str
    event: str
    relation: str
    shares: Decimal
    legs: tuple[PlannedLeg, ...]
    worst_cost_usdc: Decimal
    worst_fees_usdc: Decimal
    guaranteed_payout_usdc: Decimal
    locked_profit_usdc: Decimal
    edge_per_share: Decimal
    max_orphan_loss_usdc: Decimal
    prepared_at_ms: int

    def as_dict(self) -> dict:
        return {
            "plan_id": self.plan_id,
            "event": self.event,
            "relation": self.relation,
            "shares": float(self.shares),
            "worst_cost_usdc": float(self.worst_cost_usdc),
            "worst_fees_usdc": float(self.worst_fees_usdc),
            "guaranteed_payout_usdc": float(self.guaranteed_payout_usdc),
            "locked_profit_usdc": float(self.locked_profit_usdc),
            "edge_per_share": float(self.edge_per_share),
            "max_orphan_loss_usdc": float(self.max_orphan_loss_usdc),
            "prepared_at_ms": self.prepared_at_ms,
            "legs": [
                {
                    "token_id": leg.token_id,
                    "label": leg.label,
                    "side": "BUY",
                    "order_type": "FOK",
                    "shares": float(leg.shares),
                    "limit_price": float(leg.limit_price),
                    "fee_rate": float(leg.fee_rate),
                    "tick_size": float(leg.tick_size),
                    "min_order_size": float(leg.min_order_size),
                    "book_hash": leg.book_hash,
                }
                for leg in self.legs
            ],
        }


@dataclass(frozen=True)
class ShadowLegResult:
    token_id: str
    filled: bool
    shares: Decimal
    cost_usdc: Decimal
    fees_usdc: Decimal


@dataclass(frozen=True)
class ShadowBatchResult:
    plan_id: str
    observed_at_ms: int
    outcome: str
    legs: tuple[ShadowLegResult, ...]
    complete_cost_usdc: Decimal
    complete_fees_usdc: Decimal
    locked_profit_usdc: Decimal
    stranded_cost_usdc: Decimal
    worst_case_pnl_usdc: Decimal

    def as_dict(self) -> dict:
        return {
            "plan_id": self.plan_id,
            "observed_at_ms": self.observed_at_ms,
            "outcome": self.outcome,
            "complete_cost_usdc": float(self.complete_cost_usdc),
            "complete_fees_usdc": float(self.complete_fees_usdc),
            "locked_profit_usdc": float(self.locked_profit_usdc),
            "stranded_cost_usdc": float(self.stranded_cost_usdc),
            "worst_case_pnl_usdc": float(self.worst_case_pnl_usdc),
            "legs": [
                {
                    "token_id": leg.token_id,
                    "filled": leg.filled,
                    "shares": float(leg.shares),
                    "cost_usdc": float(leg.cost_usdc),
                    "fees_usdc": float(leg.fees_usdc),
                }
                for leg in self.legs
            ],
        }


def taker_fee(shares: Decimal, price: Decimal, rate: Decimal) -> Decimal:
    """Conservative V2 taker fee using the documented platform formula.

    The protocol rounds fees to five decimal places.  Rounding upward here is
    intentionally pessimistic so the planner never creates edge from rounding.
    """
    if rate <= 0:
        return D("0")
    raw = shares * rate * price * (D("1") - price)
    return raw.quantize(FIVE_DP, rounding=ROUND_CEILING)


def _timestamp_ms(value, fallback: int) -> int:
    """Parse CLOB millisecond or ISO timestamps; fallback is receipt time."""
    try:
        numeric = int(value)
        return numeric * 1_000 if numeric < 100_000_000_000 else numeric
    except (TypeError, ValueError):
        pass
    if isinstance(value, str):
        try:
            parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
            return int(parsed.timestamp() * 1_000)
        except ValueError:
            pass
    return fallback


def _limit_price(book: Book, shares: Decimal, slippage_ticks: int) -> Decimal | None:
    worst = book.worst_ask_for(shares)
    if worst is None:
        return None
    limit = worst + book.tick_size * slippage_ticks
    # Valid CLOB prices are strictly between zero and one.
    return limit if limit < D("1") else None


def _fill_at_limit(book: Book, shares: Decimal, limit: Decimal, rate: Decimal):
    remaining = shares
    fills = []
    for level in book.asks:
        if level.price > limit:
            break
        quantity = min(remaining, level.size)
        if quantity > 0:
            fills.append((quantity, level.price))
            remaining -= quantity
        if remaining <= 0:
            break
    if remaining > 0:
        return None
    cost = sum((quantity * price for quantity, price in fills), D("0"))
    fees = sum((taker_fee(quantity, price, rate) for quantity, price in fills), D("0"))
    return cost, fees


def _candidate_sizes(books: list[Book], max_cost: Decimal, slippage_ticks: int) -> list[Decimal]:
    minimum = max(book.min_order_size for book in books)
    maximum = min(book.depth for book in books)
    if maximum < minimum:
        return []

    breakpoints = {minimum, maximum}
    for book in books:
        breakpoints.update(size for size in book.cumulative_sizes() if minimum <= size <= maximum)

    # Each interval has constant limit prices.  Add the exact budget boundary
    # inside it so a profitable plan can use the full configured capital cap.
    ordered = sorted(breakpoints)
    candidates = set(ordered)
    previous = minimum
    for endpoint in ordered:
        limits = [_limit_price(book, endpoint, slippage_ticks) for book in books]
        if all(limit is not None for limit in limits):
            unit_cost = sum(limits, D("0"))
            by_budget = max_cost / unit_cost if unit_cost > 0 else D("0")
            if previous <= by_budget <= endpoint:
                candidates.add(by_budget)
        previous = endpoint
    return sorted(size for size in candidates if minimum <= size <= maximum)


def prepare_equal_payout_plan(
    *,
    event: str,
    relation: str,
    legs: list[LegRequest],
    books: dict[str, Book],
    prepared_at_ms: int,
    max_book_age_ms: int,
    max_interleg_skew_ms: int,
    max_cost_usdc,
    max_orphan_loss_usdc,
    min_edge_per_share,
    min_profit_usdc,
    slippage_ticks: int = 1,
) -> ExecutionPlan | None:
    """Size a basket whose logical minimum payout is one USDC per share."""
    if len(legs) < 2 or len({leg.token_id for leg in legs}) != len(legs):
        return None
    if slippage_ticks < 0:
        return None
    try:
        selected = [books[leg.token_id] for leg in legs]
    except KeyError:
        return None
    if any(prepared_at_ms < book.sampled_at_ms
           or prepared_at_ms - book.sampled_at_ms > max_book_age_ms for book in selected):
        return None
    timestamps = [book.sampled_at_ms for book in selected]
    if max(timestamps) - min(timestamps) > max_interleg_skew_ms:
        return None
    if any(not book.book_hash for book in selected):
        return None

    max_cost = decimal(max_cost_usdc)
    orphan_cap = decimal(max_orphan_loss_usdc)
    min_edge = decimal(min_edge_per_share)
    min_profit = decimal(min_profit_usdc)
    if min(max_cost, orphan_cap) <= 0 or min_edge < 0 or min_profit < 0:
        return None

    best = None
    for shares in _candidate_sizes(selected, max_cost, slippage_ticks):
        planned = []
        for request, book in zip(legs, selected):
            limit = _limit_price(book, shares, slippage_ticks)
            if limit is None:
                planned = []
                break
            planned.append(PlannedLeg(
                token_id=request.token_id,
                label=request.label,
                shares=shares,
                limit_price=limit,
                fee_rate=request.fee_rate,
                tick_size=book.tick_size,
                min_order_size=book.min_order_size,
                book_hash=book.book_hash,
            ))
        if not planned:
            continue
        cost = sum((leg.worst_cost for leg in planned), D("0"))
        fees = sum((taker_fee(shares, leg.limit_price, leg.fee_rate) for leg in planned), D("0"))
        payout = shares
        profit = payout - cost - fees
        edge = profit / shares
        # If a non-atomic batch strands losing legs, the entire submitted cost
        # can be at risk.  This deliberately pessimistic bound is the live gate.
        orphan_loss = cost + fees
        if cost + fees > max_cost or orphan_loss > orphan_cap or edge < min_edge or profit < min_profit:
            continue
        if best is None or profit > best[0]:
            best = (profit, shares, tuple(planned), cost, fees, payout, edge, orphan_loss)

    if best is None:
        return None
    profit, shares, planned, cost, fees, payout, edge, orphan_loss = best
    fingerprint = "|".join([
        event, relation, str(shares), str(prepared_at_ms),
        *[f"{leg.token_id}:{leg.limit_price}:{leg.book_hash}" for leg in planned],
    ])
    plan_id = "pm-" + hashlib.sha256(fingerprint.encode()).hexdigest()[:24]
    # Submit the least-deep legs first if an adapter cannot batch atomically.
    planned = tuple(sorted(planned, key=lambda leg: books[leg.token_id].depth))
    return ExecutionPlan(
        plan_id=plan_id,
        event=event,
        relation=relation,
        shares=shares,
        legs=planned,
        worst_cost_usdc=cost,
        worst_fees_usdc=fees,
        guaranteed_payout_usdc=payout,
        locked_profit_usdc=profit,
        edge_per_share=edge,
        max_orphan_loss_usdc=orphan_loss,
        prepared_at_ms=prepared_at_ms,
    )


def simulate_delayed_fok_batch(
    plan: ExecutionPlan,
    books: dict[str, Book],
    *,
    observed_at_ms: int,
    max_book_age_ms: int,
    max_interleg_skew_ms: int,
) -> ShadowBatchResult | None:
    """Apply fixed plan limits to the later books where sports orders match.

    FOK is atomic per leg only. A leg with insufficient depth at its original
    limit is modeled as a zero fill while other legs may fill completely.
    """
    try:
        selected = [books[leg.token_id] for leg in plan.legs]
    except KeyError:
        return None
    if any(observed_at_ms < book.sampled_at_ms
           or observed_at_ms - book.sampled_at_ms > max_book_age_ms for book in selected):
        return None
    timestamps = [book.sampled_at_ms for book in selected]
    if max(timestamps) - min(timestamps) > max_interleg_skew_ms:
        return None

    results = []
    for leg, book in zip(plan.legs, selected):
        fill = _fill_at_limit(book, leg.shares, leg.limit_price, leg.fee_rate)
        if fill is None:
            results.append(ShadowLegResult(leg.token_id, False, D("0"), D("0"), D("0")))
        else:
            cost, fees = fill
            results.append(ShadowLegResult(leg.token_id, True, leg.shares, cost, fees))

    filled = [result for result in results if result.filled]
    cost = sum((result.cost_usdc for result in filled), D("0"))
    fees = sum((result.fees_usdc for result in filled), D("0"))
    if len(filled) == len(results):
        outcome = "complete"
        locked = plan.guaranteed_payout_usdc - cost - fees
        stranded = D("0")
        worst_pnl = locked
    elif filled:
        outcome = "partial"
        locked = D("0")
        stranded = cost + fees
        worst_pnl = -stranded
    else:
        outcome = "none"
        locked = stranded = worst_pnl = D("0")
    return ShadowBatchResult(
        plan_id=plan.plan_id,
        observed_at_ms=observed_at_ms,
        outcome=outcome,
        legs=tuple(results),
        complete_cost_usdc=cost,
        complete_fees_usdc=fees,
        locked_profit_usdc=locked,
        stranded_cost_usdc=stranded,
        worst_case_pnl_usdc=worst_pnl,
    )
