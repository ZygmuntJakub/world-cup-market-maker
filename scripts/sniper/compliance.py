"""Fail-closed geographic eligibility gate for any future live adapter."""

from __future__ import annotations

from dataclasses import dataclass
import json
import urllib.request


GEOBLOCK_URL = "https://polymarket.com/api/geoblock"
CLOSE_ONLY = {"PL", "SG", "TH", "TW"}


@dataclass(frozen=True)
class Eligibility:
    can_open_positions: bool
    country: str
    region: str
    reason: str


def parse_eligibility(payload: dict) -> Eligibility:
    country = str(payload.get("country", "")).upper()
    region = str(payload.get("region", "")).upper()
    if not country:
        return Eligibility(False, country, region, "geoblock response omitted country")
    if bool(payload.get("blocked")):
        return Eligibility(False, country, region, "Polymarket reports this IP as blocked")
    if country in CLOSE_ONLY:
        return Eligibility(False, country, region, "jurisdiction is close-only")
    return Eligibility(True, country, region, "eligible")


def check_eligibility(timeout: float = 10.0) -> Eligibility:
    """Query the official endpoint; any transport/schema failure blocks opening."""
    try:
        request = urllib.request.Request(
            GEOBLOCK_URL,
            headers={"User-Agent": "wcmm-executor/1.0", "Accept": "application/json"},
        )
        with urllib.request.urlopen(request, timeout=timeout) as response:
            payload = json.loads(response.read())
        if not isinstance(payload, dict):
            raise ValueError("response is not an object")
        return parse_eligibility(payload)
    except Exception as exc:
        return Eligibility(False, "", "", f"geoblock check failed: {exc}")


if __name__ == "__main__":
    result = check_eligibility()
    print(json.dumps(result.__dict__, sort_keys=True))
    raise SystemExit(0 if result.can_open_positions else 2)
