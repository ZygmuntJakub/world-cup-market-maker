"""Fail-closed live-order adapter for prepared equal-payout plans.

Everything upstream (discovery, relation math, sizing, fee model, orphan
caps) lives in live_scan/execution and is venue-read-only. This module is
the ONLY place that can spend money, and it refuses to exist unless all of
the following hold:

  * PM_PRIVATE_KEY and PM_FUNDER are present in the environment
    (never in argv, never in the repo);
  * the kill-switch file (scripts/sniper/KILL) does not exist;
  * the cumulative spend recorded in arm-state.json stays under BUDGET_USDC.

Order semantics: every leg is a FOK limit BUY at the plan's precomputed
limit price — it fills completely at or better, or not at all. Multi-leg
batches are not atomic on Polymarket; if only some legs fill, the adapter
immediately tries to flatten the filled legs with FOK sells and, on any
failure, writes the kill-switch itself and stops trading for human review.

Wallet setup (once, by the human):
  Polymarket account -> settings -> export private key. For email/Magic
  accounts the funds sit in a proxy wallet: PM_FUNDER is that proxy address
  and PM_SIGNATURE_TYPE=1. For browser-wallet accounts use signature type 2
  with the same funder semantics; for a bare EOA use 0 and the EOA address.
"""

from __future__ import annotations

import inspect
import json
import logging
import os
import string
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from decimal import Decimal
from pathlib import Path

from execution import ExecutionPlan

logger = logging.getLogger(__name__)
_HEX_DIGITS = frozenset(string.hexdigits)
_BYTES32_ZERO = f"0x{'0' * 64}"

HOST = "https://clob.polymarket.com"
CHAIN_ID = 137  # Polygon mainnet
BUDGET_USDC = Decimal("100")

HERE = Path(__file__).resolve().parent
KILL_FILE = HERE / "KILL"
STATE_FILE = HERE / "arm-state.json"
JOURNAL_FILE = HERE / "arm-journal.ndjson"


def _normalize_builder_code(raw: str) -> str | None:
    """Validate and normalize an optional 64-hex bytes32 Polymarket builder code."""
    value = raw.strip()
    if not value:
        return None
    hex_part = value[2:] if value.lower().startswith("0x") else value
    if len(hex_part) != 64 or not all(ch in _HEX_DIGITS for ch in hex_part):
        logger.warning(
            "Ignoring invalid builder code (%s): expected 64 hex chars (optional 0x prefix)",
            "PM_BUILDER_CODE/POLYMARKET_BUILDER_CODE",
        )
        return None
    normalized = f"0x{hex_part.lower()}"
    if normalized == _BYTES32_ZERO:
        logger.warning("Ignoring all-zero PM_BUILDER_CODE/POLYMARKET_BUILDER_CODE")
        return None
    return normalized


def _optional_builder_kwargs(client_cls) -> dict:
    """Return optional BuilderConfig kwargs when PM_BUILDER_CODE or POLYMARKET_BUILDER_CODE is set."""
    raw = os.environ.get("PM_BUILDER_CODE", "").strip() or os.environ.get("POLYMARKET_BUILDER_CODE", "")
    normalized = _normalize_builder_code(raw)
    if not normalized:
        return {}
    try:
        sig = inspect.signature(client_cls)
    except (TypeError, ValueError):
        sig = None
    if sig is not None:
        accepts_builder = (
            "builder_config" in sig.parameters
            or any(p.kind == inspect.Parameter.VAR_KEYWORD for p in sig.parameters.values())
        )
        if not accepts_builder:
            logger.warning("ClobClient does not accept builder_config; ignoring builder code")
            return {}
    try:
        from py_clob_client_v2.clob_types import BuilderConfig
    except ImportError:
        logger.warning("BuilderConfig unavailable in py_clob_client_v2; ignoring builder code")
        return {}
    return {"builder_config": BuilderConfig(builder_code=normalized)}


class ArmRefused(RuntimeError):
    """The adapter's preconditions are not met — treat as dry-run."""


def _journal(record: dict) -> None:
    record["ts_ms"] = int(time.time() * 1000)
    with open(JOURNAL_FILE, "a") as f:
        f.write(json.dumps(record) + "\n")


def _load_state() -> dict:
    if STATE_FILE.exists():
        return json.loads(STATE_FILE.read_text())
    return {"spent_usdc": 0.0, "baskets": []}


def _save_state(state: dict) -> None:
    tmp = STATE_FILE.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(state, indent=2))
    tmp.replace(STATE_FILE)


class ArmedExecutor:
    def __init__(self):
        key = os.environ.get("PM_PRIVATE_KEY", "").strip()
        funder = os.environ.get("PM_FUNDER", "").strip()
        sig_type = int(os.environ.get("PM_SIGNATURE_TYPE", "1"))
        if not key or not funder:
            raise ArmRefused("PM_PRIVATE_KEY / PM_FUNDER not set — armed mode unavailable")
        if KILL_FILE.exists():
            raise ArmRefused(f"kill switch present: {KILL_FILE}")

        from py_clob_client_v2 import ClobClient  # heavyweight import kept lazy

        builder_kwargs = _optional_builder_kwargs(ClobClient)
        self.client = ClobClient(
            host=HOST, chain_id=CHAIN_ID, key=key,
            signature_type=sig_type, funder=funder,
            **builder_kwargs,
        )
        creds = self.client.create_or_derive_api_key()
        self.client.set_api_creds(creds)
        self.lock = threading.Lock()
        _journal({"kind": "armed", "funder": funder, "sig_type": sig_type})
        print(f"ARMED: funder …{funder[-6:]} budget=${BUDGET_USDC} kill={KILL_FILE}")

    # ── Guards ────────────────────────────────────────────────────────────────

    def _precheck(self, plan: ExecutionPlan) -> str | None:
        if KILL_FILE.exists():
            return "kill switch present"
        state = _load_state()
        planned = float(plan.worst_cost_usdc + plan.worst_fees_usdc)
        if Decimal(str(state["spent_usdc"])) + Decimal(str(planned)) > BUDGET_USDC:
            return (f"budget: spent {state['spent_usdc']:.2f} + plan {planned:.2f} "
                    f"> {BUDGET_USDC}")
        return None

    # ── Orders ────────────────────────────────────────────────────────────────

    def _post_leg(self, leg, side: str, price: Decimal, size: Decimal, neg_risk: bool):
        from py_clob_client_v2.clob_types import (
            OrderArgs, OrderType, PartialCreateOrderOptions,
        )
        args = OrderArgs(
            token_id=leg.token_id,
            price=float(price),
            size=float(size),
            side=side,
        )
        options = PartialCreateOrderOptions(
            tick_size=str(leg.tick_size), neg_risk=neg_risk,
        )
        signed = self.client.create_order(args, options)
        return self.client.post_order(signed, OrderType.FOK)

    @staticmethod
    def _filled(resp) -> bool:
        if not isinstance(resp, dict):
            return False
        if resp.get("errorMsg"):
            return False
        status = str(resp.get("status", "")).lower()
        return bool(resp.get("success")) and status in ("matched", "live", "")

    def execute(self, plan: ExecutionPlan, market_meta: dict) -> dict:
        """Submits the whole plan as concurrent FOK legs. Returns a result
        record (also journaled). market_meta: token_id -> discovery meta
        (for neg_risk flags)."""
        with self.lock:
            reason = self._precheck(plan)
            if reason:
                result = {"kind": "refused", "plan_id": plan.plan_id, "reason": reason}
                _journal(result)
                return result

            _journal({"kind": "submitting", **plan.as_dict()})
            responses = []
            with ThreadPoolExecutor(max_workers=len(plan.legs)) as pool:
                futures = [
                    pool.submit(
                        self._post_leg, leg, "BUY", leg.limit_price, leg.shares,
                        bool(market_meta.get(leg.token_id, {}).get("neg_risk")),
                    )
                    for leg in plan.legs
                ]
                for leg, fut in zip(plan.legs, futures):
                    try:
                        resp = fut.result(timeout=15)
                    except Exception as e:  # network/unknown state — fail closed
                        resp = {"errorMsg": f"exception: {e}", "unknown_state": True}
                    responses.append((leg, resp))

            filled = [(leg, r) for leg, r in responses if self._filled(r)]
            unknown = [(leg, r) for leg, r in responses
                       if isinstance(r, dict) and r.get("unknown_state")]
            outcome = ("complete" if len(filled) == len(plan.legs)
                       else "none" if not filled else "partial")

            result = {
                "kind": "executed", "plan_id": plan.plan_id, "outcome": outcome,
                "filled_legs": len(filled), "total_legs": len(plan.legs),
                "responses": [
                    {"token_id": leg.token_id, "label": leg.label,
                     "resp": {k: r.get(k) for k in
                              ("success", "status", "orderID", "errorMsg")}
                     if isinstance(r, dict) else str(r)}
                    for leg, r in responses
                ],
            }

            state = _load_state()
            if outcome == "complete":
                state["spent_usdc"] += float(plan.worst_cost_usdc + plan.worst_fees_usdc)
                state["baskets"].append({
                    "plan_id": plan.plan_id, "event": plan.event,
                    "locked_profit_usdc": float(plan.locked_profit_usdc),
                })
            elif outcome == "partial":
                # Non-atomic batch stranded — flatten what filled, then stop.
                result["remediation"] = self._flatten(filled, market_meta)
            _save_state(state)

            if unknown or outcome == "partial":
                KILL_FILE.write_text(
                    f"auto-kill: plan {plan.plan_id} outcome={outcome} "
                    f"unknown={len(unknown)} — human review required\n")
                result["killed"] = True
                print(f"KILL SWITCH SET after plan {plan.plan_id} ({outcome})")

            _journal(result)
            return result

    def _flatten(self, filled_legs, market_meta) -> list[dict]:
        """Best-effort FOK sells of stranded legs, two ticks through the bid."""
        out = []
        for leg, _ in filled_legs:
            try:
                book = self.client.get_order_book(leg.token_id)
                bids = getattr(book, "bids", None) or []
                best_bid = max((Decimal(str(l.price)) for l in bids), default=None)
                if best_bid is None:
                    raise RuntimeError("no bids to flatten into")
                price = best_bid - leg.tick_size * 2
                resp = self._post_leg(leg, "SELL", price, leg.shares,
                                      bool(market_meta.get(leg.token_id, {}).get("neg_risk")))
                out.append({"token_id": leg.token_id, "sold": self._filled(resp),
                            "price": float(price)})
            except Exception as e:
                out.append({"token_id": leg.token_id, "sold": False, "error": str(e)})
        return out


def selftest() -> None:
    """No-credentials path must refuse; with credentials it must only
    authenticate — never place an order."""
    try:
        ArmedExecutor()
        print("credentials present: client authenticated (no orders placed)")
    except ArmRefused as e:
        print(f"fail-closed OK: {e}")


if __name__ == "__main__":
    selftest()
