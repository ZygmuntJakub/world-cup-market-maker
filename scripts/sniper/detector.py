"""Fee-aware YES-basket dislocation detector.

The trade: on a Polymarket negRisk 3-way set (home/draw/away), exactly one
outcome resolves YES at $1. If the sum of the three best asks (plus taker
fees, plus a safety margin) is below $1, buying one YES share of each leg
locks a riskless profit at resolution.

These dislocations appear when one leg's book goes stale during a repricing
(usually right after a goal) — measured on our recorded top-of-book data:
66 moments over two weeks, up to 11.2c/$1 deep, median lifetime ~6s.

Fee model for legacy recordings (conservative fallback feeRate = 0.05):
    fee_per_leg = shares * 0.05 * p * (1 - p)
Symmetric around p=0.5, so post-goal extreme prices (0.85/0.08/0.02) carry
much lower fees than mid-range prices — which is exactly why the post-goal
YES basket survives fees while the quiet-period NO basket does not.
"""

from __future__ import annotations

from dataclasses import dataclass
import math

SPORTS_FEE_RATE = 0.05


def taker_fee(shares: float, price: float, fee_rate: float = SPORTS_FEE_RATE) -> float:
    """Taker fee in USDC for one fill (official formula)."""
    return shares * fee_rate * price * (1.0 - price)


@dataclass
class BasketQuote:
    """Best asks and their displayed sizes (in shares) for the three legs."""

    asks: tuple[float, float, float]
    ask_sizes: tuple[float, float, float]
    # Historical samples did not record this authoritative book field. Five
    # shares is a conservative research default, not a live-order assumption.
    min_order_sizes: tuple[float, float, float] = (5.0, 5.0, 5.0)

    def executable_shares(self) -> float:
        """Shares fillable on every leg at the displayed top of book."""
        return min(self.ask_sizes)


@dataclass
class Opportunity:
    shares: float
    cost: float            # USDC to buy the basket (before fees)
    fees: float            # taker fees across the three legs
    net_edge_per_share: float
    net_profit: float      # (1 - cost/share - fees/share) * shares

    def __str__(self) -> str:
        return (
            f"basket {self.shares:.0f} shares: cost={self.cost:.2f} fees={self.fees:.4f} "
            f"edge={self.net_edge_per_share * 100:.2f}c/share net=+{self.net_profit:.2f} USDC"
        )


def detect(
    quote: BasketQuote,
    min_net_edge: float,
    max_basket_usdc: float,
) -> Opportunity | None:
    """Returns the sized opportunity if the basket clears fees + margin.

    `min_net_edge` is the required profit per share AFTER fees (e.g. 0.02
    = 2 cents per $1 basket). `max_basket_usdc` caps the cost we're willing
    to put into a single basket.
    """
    values = (*quote.asks, *quote.ask_sizes, *quote.min_order_sizes,
              min_net_edge, max_basket_usdc)
    if not all(math.isfinite(v) for v in values):
        return None
    if any(size <= 0 for size in quote.ask_sizes + quote.min_order_sizes):
        return None
    if min_net_edge < 0 or max_basket_usdc <= 0:
        return None
    sum_ask = sum(quote.asks)
    if sum_ask >= 1.0:
        return None
    # Any ask at 0 or 1 is a broken/empty book — never trade into it.
    if any(a <= 0.0 or a >= 1.0 for a in quote.asks):
        return None

    fees_per_share = sum(taker_fee(1.0, a) for a in quote.asks)
    net_edge = 1.0 - sum_ask - fees_per_share
    if net_edge < min_net_edge:
        return None

    # The CLOB exposes minimum order size in shares for every book.
    min_shares = max(quote.min_order_sizes)
    # Fees are cash too; the all-in plan must remain inside the budget.
    max_shares_by_budget = max_basket_usdc / (sum_ask + fees_per_share)
    shares = min(quote.executable_shares(), max_shares_by_budget)
    if shares < min_shares:
        return None  # market-specific share minimum does not fit budget/book

    cost = shares * sum_ask
    fees = shares * fees_per_share
    return Opportunity(
        shares=shares,
        cost=cost,
        fees=fees,
        net_edge_per_share=net_edge,
        net_profit=shares * net_edge,
    )


# ── Self-test ─────────────────────────────────────────────────────────────────

if __name__ == "__main__":
    # Worked example: post-goal dislocation 0.85/0.06/0.02 (sum 0.93).
    q = BasketQuote(asks=(0.85, 0.06, 0.02), ask_sizes=(500, 800, 1200),
                    min_order_sizes=(50, 50, 50))
    fees = sum(taker_fee(1.0, a) for a in q.asks)
    assert abs(fees - 0.05 * (0.85 * 0.15 + 0.06 * 0.94 + 0.02 * 0.98)) < 1e-12
    # This synthetic market's 50-share minimum does not fit a $25 cap.
    assert detect(q, min_net_edge=0.02, max_basket_usdc=25.0) is None
    opp = detect(q, min_net_edge=0.02, max_basket_usdc=60.0)
    assert opp is not None
    assert abs(opp.net_edge_per_share - (1.0 - 0.93 - fees)) < 1e-12
    assert opp.cost + opp.fees <= 60.0 + 1e-9
    assert opp.shares >= max(q.min_order_sizes)
    # Quiet-period NO-basket equivalent (mid prices) must NOT fire: the fee
    # curve peaks at 0.5 and eats the shallow edge.
    q_mid = BasketQuote(asks=(0.44, 0.33, 0.22), ask_sizes=(500, 500, 500))  # sum 0.99
    assert detect(q_mid, min_net_edge=0.02, max_basket_usdc=25.0) is None
    # Broken book never trades.
    q_broken = BasketQuote(asks=(0.0, 0.4, 0.3), ask_sizes=(1, 1, 1))
    assert detect(q_broken, min_net_edge=0.02, max_basket_usdc=25.0) is None
    q_nan = BasketQuote(asks=(float("nan"), 0.4, 0.3), ask_sizes=(10, 10, 10))
    assert detect(q_nan, min_net_edge=0.02, max_basket_usdc=25.0) is None
    print("detector self-test OK")
    print("example:", detect(q, min_net_edge=0.02, max_basket_usdc=60.0))
