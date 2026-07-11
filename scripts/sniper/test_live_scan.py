from decimal import Decimal as D
import json
import unittest
from unittest.mock import patch

from execution import Book, Level
from live_scan import discover, evaluate


def book(token, ask):
    return Book(str(token), (Level(D(str(ask)), D("10")),), D("0.01"), D("1"),
                10_000, f"hash-{token}")


def market(question, yes, no):
    return {
        "question": question,
        "clobTokenIds": json.dumps([str(yes), str(no)]),
        "outcomes": json.dumps(["Yes", "No"]),
        "active": True,
        "closed": False,
        "feesEnabled": False,
    }


class LiveScannerTests(unittest.TestCase):
    def test_implication_buys_actual_no_token(self):
        markets = {
            "1": {"yes_token": "1", "no_token": "2", "fee_rate": 0.0,
                  "question": "subset", "outcome": "YES"},
            "2": {"yes_token": "1", "no_token": "2", "fee_rate": 0.0,
                  "question": "subset", "outcome": "NO"},
            "3": {"yes_token": "3", "no_token": "4", "fee_rate": 0.0,
                  "question": "superset", "outcome": "YES"},
            "4": {"yes_token": "3", "no_token": "4", "fee_rate": 0.0,
                  "question": "superset", "outcome": "NO"},
        }
        books = {"2": book(2, 0.60), "3": book(3, 0.30)}
        relation = {"kind": "IMPLIES", "event": "match", "sub": "1", "sup": "3",
                    "desc": "subset implies superset"}
        hits = list(evaluate([relation], books, markets))
        self.assertEqual(len(hits), 1)
        self.assertEqual([leg["token_id"] for leg in hits[0]["legs"]], ["3", "2"])
        self.assertEqual([leg["outcome"] for leg in hits[0]["legs"]], ["YES", "NO"])

    def test_incomplete_exact_score_and_spreads_are_not_relations(self):
        exact = [market(f"Exact score {i}-0", 100 + i * 2, 101 + i * 2) for i in range(5)]
        spreads = [market("Team spread +1.5", 300, 301),
                   market("Team spread +2.5", 302, 303)]

        def fake_http(url):
            if "-exact-score" in url:
                return [{"markets": exact}]
            if "-more-markets" in url:
                return [{"markets": spreads}]
            return []

        with patch("live_scan.http_json", side_effect=fake_http):
            _, relations = discover(["match"])
        self.assertFalse(any(r["kind"] == "BASKET" for r in relations))
        self.assertFalse(any(r["kind"] == "LADDER" for r in relations))

    def test_exact_score_requires_explicit_other(self):
        exact = [market(f"Exact score {i}-0", 100 + i * 2, 101 + i * 2) for i in range(5)]
        exact.append(market("Any Other Score", 500, 501))

        def fake_http(url):
            return [{"markets": exact}] if "-exact-score" in url else []

        with patch("live_scan.http_json", side_effect=fake_http):
            _, relations = discover(["match"])
        baskets = [relation for relation in relations if relation["kind"] == "BASKET"]
        self.assertEqual(len(baskets), 1)
        self.assertTrue(baskets[0]["exact_score"])


if __name__ == "__main__":
    unittest.main()
