"""Fee-aware YES-basket dislocation detector.

The trade: on a Polymarket negRisk 3-way set (home/draw/away), exactly one
outcome resolves YES at $1. If the sum of the three best asks (plus taker
fees, plus a safety margin) is below $1, buying one YES share of each leg
locks a riskless profit at resolution.

These dislocations appear when one leg's book goes stale during a repricing
(usually right after a goal) — measured on our recorded top-of-book data:
66 moments over two weeks, up to 11.2c/$1 deep, median lifetime ~6s.

Fee model (Polymarket, March 2026 schedule, Sports feeRate = 0.05):
    fee_per_leg = shares * 0.05 * p * (1 - p)
Symmetric around p=0.5, so post-goal extreme prices (0.85/0.08/0.02) carry
much lower fees than mid-range prices — which is exactly why the post-goal
YES basket survives fees while the quiet-period NO basket does not.
"""

from __future__ import annotations

from dataclasses import dataclass

SPORTS_FEE_RATE = 0.05


def taker_fee(shares: float, price: float, fee_rate: float = SPORTS_FEE_RATE) -> float:
    """Taker fee in USDC for one fill (official formula)."""
    return shares * fee_rate * price * (1.0 - price)


@dataclass
class BasketQuote:
    """Best asks and their displayed sizes (in shares) for the three legs."""

    asks: tuple[float, float, float]
    ask_sizes: tuple[float, float, float]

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

    # Polymarket requires ≥ $1 notional per order, so the cheapest leg sets
    # a floor on basket size: shares ≥ 1 / min_ask.
    min_shares = 1.0 / min(quote.asks)
    max_shares_by_budget = max_basket_usdc / sum_ask
    shares = min(quote.executable_shares(), max_shares_by_budget)
    if shares < min_shares:
        return None  # the $1-per-order floor doesn't fit the budget/book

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
    q = BasketQuote(asks=(0.85, 0.06, 0.02), ask_sizes=(500, 800, 1200))
    fees = sum(taker_fee(1.0, a) for a in q.asks)
    assert abs(fees - 0.05 * (0.85 * 0.15 + 0.06 * 0.94 + 0.02 * 0.98)) < 1e-12
    # $25 cap cannot host the $1-per-order floor of the 0.02 leg (needs
    # ≥50 shares ≈ $46.5 basket) — must not trade.
    assert detect(q, min_net_edge=0.02, max_basket_usdc=25.0) is None
    opp = detect(q, min_net_edge=0.02, max_basket_usdc=60.0)
    assert opp is not None
    assert abs(opp.net_edge_per_share - (1.0 - 0.93 - fees)) < 1e-12
    assert opp.cost <= 60.0 + 1e-9
    assert opp.shares * min(q.asks) >= 1.0, "every leg order must clear the $1 minimum"
    # Quiet-period NO-basket equivalent (mid prices) must NOT fire: the fee
    # curve peaks at 0.5 and eats the shallow edge.
    q_mid = BasketQuote(asks=(0.44, 0.33, 0.22), ask_sizes=(500, 500, 500))  # sum 0.99
    assert detect(q_mid, min_net_edge=0.02, max_basket_usdc=25.0) is None
    # Broken book never trades.
    q_broken = BasketQuote(asks=(0.0, 0.4, 0.3), ask_sizes=(1, 1, 1))
    assert detect(q_broken, min_net_edge=0.02, max_basket_usdc=25.0) is None
    print("detector self-test OK")
    print("example:", detect(q, min_net_edge=0.02, max_basket_usdc=60.0))
