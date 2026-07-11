from decimal import Decimal as D
import unittest

from execution import (
    Book, LegRequest, Level, prepare_equal_payout_plan,
    simulate_delayed_fok_batch, taker_fee,
)


def book(token, asks, *, minimum="5", tick="0.01", ts=10_000):
    return Book(str(token), tuple(Level(D(p), D(s)) for p, s in asks),
                D(tick), D(minimum), ts, f"hash-{token}")


def request(token, rate="0.03"):
    return LegRequest(str(token), D(rate), f"token-{token}")


def plan(books, **overrides):
    args = dict(
        event="match", relation="basket", legs=[request(t) for t in books], books=books,
        prepared_at_ms=10_500, max_book_age_ms=1_000, max_interleg_skew_ms=250,
        max_cost_usdc="100",
        max_orphan_loss_usdc="100", min_edge_per_share="0.005",
        min_profit_usdc="0.10", slippage_ticks=0,
    )
    args.update(overrides)
    return prepare_equal_payout_plan(**args)


class ExecutionPlannerTests(unittest.TestCase):
    def test_walks_depth_and_sizes_equal_payout(self):
        books = {
            "1": book(1, [("0.40", "5"), ("0.42", "20")]),
            "2": book(2, [("0.30", "25")]),
            "3": book(3, [("0.20", "25")]),
        }
        result = plan(books)
        self.assertIsNotNone(result)
        self.assertEqual(result.shares, D("25"))
        self.assertEqual([leg.limit_price for leg in result.legs],
                         [D("0.42"), D("0.30"), D("0.20")])
        self.assertGreater(result.locked_profit_usdc, 0)

    def test_slippage_buffer_can_remove_fake_edge(self):
        books = {
            "1": book(1, [("0.40", "20")]),
            "2": book(2, [("0.30", "20")]),
            "3": book(3, [("0.27", "20")]),
        }
        self.assertIsNotNone(plan(books, slippage_ticks=0, min_edge_per_share="0"))
        self.assertIsNone(plan(books, slippage_ticks=1, min_edge_per_share="0"))

    def test_uses_market_minimum_share_size(self):
        books = {
            "1": book(1, [("0.80", "4")], minimum="5"),
            "2": book(2, [("0.05", "20")], minimum="5"),
            "3": book(3, [("0.05", "20")], minimum="5"),
        }
        self.assertIsNone(plan(books))

    def test_stale_or_duplicate_books_fail_closed(self):
        books = {
            "1": book(1, [("0.4", "20")], ts=1),
            "2": book(2, [("0.3", "20")], ts=1),
            "3": book(3, [("0.2", "20")], ts=1),
        }
        self.assertIsNone(plan(books))
        fresh = {"1": book(1, [("0.4", "20")]), "2": book(2, [("0.3", "20")])}
        self.assertIsNone(plan(fresh, legs=[request("1"), request("1")]))

    def test_cross_leg_snapshot_skew_fails_closed(self):
        books = {
            "1": book(1, [("0.4", "20")], ts=10_000),
            "2": book(2, [("0.3", "20")], ts=10_400),
            "3": book(3, [("0.2", "20")], ts=10_000),
        }
        self.assertIsNone(plan(books))

    def test_orphan_loss_cap_limits_non_atomic_batch(self):
        books = {
            "1": book(1, [("0.4", "50")]),
            "2": book(2, [("0.3", "50")]),
            "3": book(3, [("0.2", "50")]),
        }
        result = plan(books, max_orphan_loss_usdc="10", min_profit_usdc="0.01")
        self.assertIsNotNone(result)
        self.assertLessEqual(result.max_orphan_loss_usdc, D("10"))

    def test_fee_rounds_against_the_strategy(self):
        self.assertEqual(taker_fee(D("1"), D("0.5"), D("0.03")), D("0.00750"))
        self.assertEqual(taker_fee(D("0.001"), D("0.01"), D("0.03")), D("0.00001"))

    def test_delayed_batch_records_mixed_fok_results(self):
        initial = {
            "1": book(1, [("0.4", "20")]),
            "2": book(2, [("0.3", "20")]),
            "3": book(3, [("0.2", "20")]),
        }
        prepared = plan(initial, max_cost_usdc="10", min_profit_usdc="0.01")
        self.assertIsNotNone(prepared)
        later = {
            "1": book(1, [("0.4", "20")], ts=11_500),
            "2": book(2, [("0.5", "20")], ts=11_500),  # beyond original limit
            "3": book(3, [("0.2", "20")], ts=11_500),
        }
        result = simulate_delayed_fok_batch(
            prepared, later, observed_at_ms=11_600,
            max_book_age_ms=500, max_interleg_skew_ms=100,
        )
        self.assertEqual(result.outcome, "partial")
        self.assertEqual(sum(leg.filled for leg in result.legs), 2)
        self.assertLess(result.worst_case_pnl_usdc, 0)

    def test_delayed_complete_batch_uses_actual_depth_cost(self):
        initial = {
            "1": book(1, [("0.4", "20")]),
            "2": book(2, [("0.3", "20")]),
            "3": book(3, [("0.2", "20")]),
        }
        prepared = plan(initial, max_cost_usdc="10", min_profit_usdc="0.01")
        later = {token: book(token, [(str(b.asks[0].price), "20")], ts=11_500)
                 for token, b in initial.items()}
        result = simulate_delayed_fok_batch(
            prepared, later, observed_at_ms=11_600,
            max_book_age_ms=500, max_interleg_skew_ms=100,
        )
        self.assertEqual(result.outcome, "complete")
        self.assertGreater(result.locked_profit_usdc, 0)


if __name__ == "__main__":
    unittest.main()
