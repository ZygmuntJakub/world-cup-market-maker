"""Profitability gate for delayed, non-atomic shadow executions."""

from __future__ import annotations

import argparse
import json
import math
import random


def summarize(
    records: list[dict],
    min_attempts: int = 100,
    min_events: int = 30,
    bootstrap_samples: int = 5000,
) -> dict:
    unique = {}
    for record in records:
        result = record.get("delayed_result")
        plan_id = record.get("plan_id")
        if plan_id and isinstance(result, dict):
            unique.setdefault(plan_id, (record, result))

    pnls = []
    event_pnls = {}
    missing_event = 0
    outcomes = {"complete": 0, "partial": 0, "none": 0, "invalid": 0}
    for plan_id, (record, result) in unique.items():
        outcome = result.get("outcome", "invalid")
        outcomes[outcome if outcome in outcomes else "invalid"] += 1
        if outcome == "complete":
            pnls.append(float(result.get("locked_profit_usdc", 0.0)))
        elif outcome == "partial":
            pnls.append(float(result.get("worst_case_pnl_usdc", 0.0)))
        else:
            pnls.append(0.0)
        event = record.get("event")
        if not event:
            missing_event += 1
            event = f"missing:{plan_id}"
        event_pnls[event] = event_pnls.get(event, 0.0) + pnls[-1]

    attempts = len(pnls)
    independent_events = len(event_pnls) - missing_event
    total = sum(pnls)
    mean = total / attempts if attempts else 0.0
    lower = float("-inf")
    independent_pnls = list(event_pnls.values()) if not missing_event else []
    if independent_pnls and bootstrap_samples > 0:
        rng = random.Random(42)
        means = sorted(
            sum(rng.choice(independent_pnls) for _ in independent_pnls) / len(independent_pnls)
            for _ in range(bootstrap_samples)
        )
        lower = means[max(0, int(0.025 * bootstrap_samples) - 1)]
    capture_rate = outcomes["complete"] / attempts if attempts else 0.0
    partial_rate = outcomes["partial"] / attempts if attempts else 0.0
    reasons = []
    if attempts < min_attempts:
        reasons.append(f"need at least {min_attempts} unique shadow attempts")
    if missing_event:
        reasons.append("some attempts lack an event identifier")
    if independent_events < min_events:
        reasons.append(f"need at least {min_events} independent events")
    if outcomes["partial"] > 0:
        reasons.append("observed non-atomic partial fills")
    if not math.isfinite(lower) or lower <= 0:
        reasons.append("event-clustered 95% bootstrap lower bound is not positive")
    return {
        "attempts": attempts,
        "independent_events": independent_events,
        "outcomes": outcomes,
        "complete_capture_rate": capture_rate,
        "partial_rate": partial_rate,
        "conservative_total_pnl_usdc": total,
        "mean_pnl_per_attempt_usdc": mean,
        "pnl_per_event_lower_95_usdc": lower if math.isfinite(lower) else None,
        "live_gate": "GO" if not reasons else "NO-GO",
        "reasons": reasons,
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("path", nargs="?", default="paper-plans.ndjson")
    parser.add_argument("--min-attempts", type=int, default=100)
    parser.add_argument("--min-events", type=int, default=30)
    args = parser.parse_args()
    records = []
    try:
        with open(args.path) as source:
            for line in source:
                try:
                    records.append(json.loads(line))
                except json.JSONDecodeError:
                    continue
    except FileNotFoundError:
        pass
    print(json.dumps(summarize(records, args.min_attempts, args.min_events), indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
