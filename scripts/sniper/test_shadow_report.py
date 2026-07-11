import unittest

from compliance import parse_eligibility
from shadow_report import summarize


def record(index, outcome, pnl):
    return {
        "plan_id": f"plan-{index}",
        "event": f"event-{index}",
        "delayed_result": {
            "outcome": outcome,
            "locked_profit_usdc": pnl if outcome == "complete" else 0,
            "worst_case_pnl_usdc": pnl,
        },
    }


class ShadowReportTests(unittest.TestCase):
    def test_partial_fill_forces_no_go(self):
        records = [record(i, "complete", 1.0) for i in range(99)]
        records.append(record(100, "partial", -10.0))
        report = summarize(records, min_attempts=100, min_events=30, bootstrap_samples=200)
        self.assertEqual(report["live_gate"], "NO-GO")
        self.assertGreater(report["partial_rate"], 0)

    def test_positive_independent_sample_can_pass_statistical_gate(self):
        records = [record(i, "complete", 0.5) for i in range(100)]
        report = summarize(records, min_attempts=100, min_events=30, bootstrap_samples=200)
        self.assertEqual(report["live_gate"], "GO")

    def test_geoblock_and_close_only_fail_closed(self):
        self.assertFalse(parse_eligibility({"blocked": True, "country": "US"}).can_open_positions)
        self.assertFalse(parse_eligibility({"blocked": False, "country": "PL"}).can_open_positions)
        self.assertTrue(parse_eligibility({"blocked": False, "country": "IE"}).can_open_positions)
        self.assertFalse(parse_eligibility({"blocked": False}).can_open_positions)


if __name__ == "__main__":
    unittest.main()
