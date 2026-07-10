# /// script
# requires-python = ">=3.10"
# dependencies = ["pandas>=2.0", "numpy>=1.24", "matplotlib>=3.7"]
# ///
"""Polymarket markout analysis — the GO/NO-GO gate from PROJEKT.md §7.

Measures whether Polymarket lags our TxLINE-driven fair value after goals by
an amount that's tradable after realistic execution constraints (top-of-book
liquidity, reaction latency, taker entry at ask / exit at bid).

Design: docs/superpowers/specs/2026-07-06-polymarket-markout-analysis-design.md

Usage:
    uv run scripts/analysis/markout_analysis.py                # full report
    uv run scripts/analysis/markout_analysis.py --self-test    # synthetic smoke test
    uv run scripts/analysis/markout_analysis.py --offline      # reuse cached dashboard JSON
"""

import argparse
import json
import sys
import urllib.request
from datetime import date
from pathlib import Path

import numpy as np
import pandas as pd

REPO_ROOT = Path(__file__).resolve().parent.parent.parent
DATA_DIR = REPO_ROOT / "recordings" / "analytics"
OUT_DIR = REPO_ROOT / "scripts" / "analysis" / "output"
DASHBOARD_URL = "http://144.91.101.159:3000/dashboard-data"

LEGS = ["home", "draw", "away"]
LATENCIES_S = [0, 1, 3, 5, 10]
STAKE_USD = 50.0
WINDOW_S = 180.0
# Exit when the bid comes within 1¢ of the *current* fair value.
CONVERGENCE_CENTS = 0.01
# A goal detected across a sampling gap this large has too uncertain a
# timestamp to anchor a latency sweep on — excluded from trades, reported.
MAX_DETECTION_GAP_S = 30.0
# The 4969cec 90-minute-semantics fix went live with the bot restart at
# 2026-07-04 21:15 CEST — fair values sampled before it carry the old
# extra-time-inclusive semantics, so the sweep is reported per era.
SEMANTICS_FIX_MS = 1_783_192_500_000

# Chart chrome (dataviz reference palette, light surface).
SURFACE = "#fcfcfb"
INK = "#0b0b0b"
INK_SECONDARY = "#52514e"
MUTED = "#898781"
GRID = "#e1e0d9"
BASELINE = "#c3c2b7"
SERIES_BLUE = "#2a78d6"   # ours
SERIES_AQUA = "#1baf7a"   # Polymarket


# ── Load ─────────────────────────────────────────────────────────────────────

def load_samples(data_dir: Path) -> pd.DataFrame:
    """One row per sample, pm_top unpacked into per-leg bid/ask/size columns."""
    rows = []
    for path in sorted(data_dir.glob("pm-samples-*.ndjson")):
        for line in path.open():
            line = line.strip()
            if not line:
                continue
            s = json.loads(line)
            row = {
                "ts_ms": s["ts_ms"],
                "fixture_id": s["fixture_id"],
                "minute": s.get("minute", 0),
                "home_goals": s["score"][0],
                "away_goals": s["score"][1],
                "in_running": s.get("in_running", False),
            }
            fair = s.get("fair")
            pm = s.get("pm") or [None, None, None]
            tops = s.get("pm_top") or [None, None, None]
            for i, leg in enumerate(LEGS):
                row[f"fair_{leg}"] = fair[i] if fair else np.nan
                row[f"pm_mid_{leg}"] = pm[i] if pm[i] is not None else np.nan
                top = tops[i]
                row[f"bid_{leg}"] = top["bid"] if top else np.nan
                row[f"ask_{leg}"] = top["ask"] if top else np.nan
                row[f"bid_size_{leg}"] = top["bid_size"] if top else np.nan
                row[f"ask_size_{leg}"] = top["ask_size"] if top else np.nan
            rows.append(row)
    df = pd.DataFrame(rows)
    df = df.sort_values(["fixture_id", "ts_ms"])
    df = df.drop_duplicates(subset=["fixture_id", "ts_ms"], keep="last")
    return df.reset_index(drop=True)


# ── Goal detection ───────────────────────────────────────────────────────────

def detect_events(df: pd.DataFrame) -> pd.DataFrame:
    """Score changes per fixture. `kind` is 'goal' (score increased) or 'var'
    (a component decreased — overturned goal / feed correction). Detection
    resolution is the sampling gap; `gap_s` records it per event."""
    events = []
    for fid, g in df.groupby("fixture_id"):
        g = g.reset_index(drop=True)
        score = g[["home_goals", "away_goals"]].to_numpy()
        changed = (np.abs(np.diff(score, axis=0)).sum(axis=1) > 0).nonzero()[0] + 1
        for i in changed:
            decreased = (score[i] < score[i - 1]).any()
            events.append({
                "fixture_id": fid,
                "goal_ts": g.at[i, "ts_ms"],
                "gap_s": (g.at[i, "ts_ms"] - g.at[i - 1, "ts_ms"]) / 1000.0,
                "minute": g.at[i, "minute"],
                "score_from": tuple(int(v) for v in score[i - 1]),
                "score_to": tuple(int(v) for v in score[i]),
                "in_running": bool(g.at[i, "in_running"]),
                "kind": "var" if decreased else "goal",
            })
    ev = pd.DataFrame(events)
    if ev.empty:
        return ev
    # Truncate each event's window at the next score change of the same
    # fixture — past that point the "gap since goal" is measuring a
    # different goal.
    ev = ev.sort_values(["fixture_id", "goal_ts"]).reset_index(drop=True)
    ev["window_end_ms"] = ev["goal_ts"] + int(WINDOW_S * 1000)
    nxt = ev.groupby("fixture_id")["goal_ts"].shift(-1)
    ev["window_end_ms"] = np.minimum(ev["window_end_ms"], nxt.fillna(np.inf))
    ev["era"] = np.where(ev["goal_ts"] < SEMANTICS_FIX_MS, "pre-fix", "post-fix")
    return ev


def primary_leg(g: pd.DataFrame, event) -> tuple[str | None, pd.DataFrame]:
    """The leg whose fair moved most at the goal, plus the −30..0s pre rows."""
    pre = g[(g["ts_ms"] < event["goal_ts"])
            & (g["ts_ms"] >= event["goal_ts"] - 30_000)]
    at = g[g["ts_ms"] == event["goal_ts"]]
    if pre.empty or at.empty:
        return None, pre
    jumps = {}
    for leg in LEGS:
        f0, f1 = pre.iloc[-1][f"fair_{leg}"], at.iloc[0][f"fair_{leg}"]
        if np.isfinite(f0) and np.isfinite(f1):
            jumps[leg] = abs(f1 - f0)
    return (max(jumps, key=jumps.get) if jumps else None), pre


# ── Lead-lag: who reprices first, us or Polymarket? ──────────────────────────

def lead_lag(df: pd.DataFrame, ev: pd.DataFrame, move: float = 0.08) -> pd.DataFrame:
    """The detected goal timestamp is when the *sampled score stat* changed —
    not when the goal happened. If Polymarket (or our own odds-driven fair)
    reprices before the score stat updates, the latency sweep's t=0 is late
    and its edge numbers are contaminated. Per event: first time, relative to
    the detected goal, that each side moved > `move` from its quiet reference
    (median over −150..−60s). Negative = repriced before the score stat."""
    rows = []
    for fid, g in df.groupby("fixture_id"):
        g = g.reset_index(drop=True)
        for _, event in ev[ev["fixture_id"] == fid].iterrows():
            leg, _ = primary_leg(g, event)
            if leg is None:
                continue
            ref = g[(g["ts_ms"] >= event["goal_ts"] - 150_000)
                    & (g["ts_ms"] < event["goal_ts"] - 60_000)]
            scan = g[(g["ts_ms"] >= event["goal_ts"] - 60_000)
                     & (g["ts_ms"] <= event["goal_ts"] + 90_000)]
            if ref.empty or scan.empty:
                continue
            row = {"fixture_id": fid, "goal_ts": event["goal_ts"],
                   "minute": event["minute"], "leg": leg, "era": event["era"]}
            for src, col in [("fair", f"fair_{leg}"), ("pm", f"pm_mid_{leg}")]:
                base = ref[col].median()
                moved = scan[np.isfinite(scan[col])
                             & ((scan[col] - base).abs() > move)]
                row[f"t_{src}_s"] = ((moved.iloc[0]["ts_ms"] - event["goal_ts"]) / 1000.0
                                     if not moved.empty else np.nan)
            row["pm_lead_s"] = row["t_fair_s"] - row["t_pm_s"]
            rows.append(row)
    return pd.DataFrame(rows)


def tradable_events(ev: pd.DataFrame) -> pd.DataFrame:
    if ev.empty:
        return ev
    return ev[
        (ev["kind"] == "goal")
        & ev["in_running"]
        & (ev["gap_s"] <= MAX_DETECTION_GAP_S)
    ].reset_index(drop=True)


# ── Latency-arb simulation ───────────────────────────────────────────────────

def simulate_event(g: pd.DataFrame, event, latency_s: float) -> list[dict]:
    """Candidate taker trades for one goal event at one assumed latency.
    Entry at ask (only legs where fair > ask), size capped by quoted ask
    liquidity, exit at bid once it converges to within 1¢ of *current* fair
    or mark-to-market at window end."""
    w = g[(g["ts_ms"] >= event["goal_ts"] + latency_s * 1000)
          & (g["ts_ms"] <= event["window_end_ms"])]
    if w.empty:
        return []
    entry = w.iloc[0]
    trades = []
    for leg in LEGS:
        fair, ask = entry[f"fair_{leg}"], entry[f"ask_{leg}"]
        ask_size = entry[f"ask_size_{leg}"]
        if not (np.isfinite(fair) and np.isfinite(ask) and ask > 0 and ask_size > 0):
            continue
        if fair <= ask:
            continue
        liq_cap = ask_size * ask
        stake = min(STAKE_USD, liq_cap)
        shares = stake / ask
        # Walk forward for the exit.
        rest = w.iloc[1:]
        exit_bid, exit_ts, converged = np.nan, None, False
        for _, r in rest.iterrows():
            f_now, bid = r[f"fair_{leg}"], r[f"bid_{leg}"]
            if not (np.isfinite(f_now) and np.isfinite(bid)):
                continue
            exit_bid, exit_ts = bid, r["ts_ms"]  # latest markable bid
            if bid >= f_now - CONVERGENCE_CENTS:
                converged = True
                break
        if exit_ts is None:
            # No markable sample after entry — cannot value the trade.
            continue
        trades.append({
            "fixture_id": event["fixture_id"],
            "goal_ts": event["goal_ts"],
            "era": event["era"],
            "latency_s": latency_s,
            "leg": leg,
            "entry_lag_s": (entry["ts_ms"] - event["goal_ts"]) / 1000.0,
            "entry_ask": ask,
            "entry_fair": fair,
            "stake": stake,
            "liq_capped": liq_cap < STAKE_USD,
            "exit_bid": exit_bid,
            "hold_s": (exit_ts - entry["ts_ms"]) / 1000.0,
            "converged": converged,
            "net": (exit_bid - ask) * shares,
        })
    return trades


def run_sweep(df: pd.DataFrame, ev: pd.DataFrame) -> pd.DataFrame:
    trades = []
    for fid, g in df.groupby("fixture_id"):
        g = g.reset_index(drop=True)
        for _, event in ev[ev["fixture_id"] == fid].iterrows():
            for latency in LATENCIES_S:
                trades.extend(simulate_event(g, event, latency))
    return pd.DataFrame(trades)


def sweep_summary(trades: pd.DataFrame) -> pd.DataFrame:
    rows = []
    for latency in LATENCIES_S:
        t = trades[trades["latency_s"] == latency] if not trades.empty else trades
        if t.empty:
            rows.append({"latency_s": latency, "trades": 0})
            continue
        rows.append({
            "latency_s": latency,
            "trades": len(t),
            "total_staked": t["stake"].sum(),
            "total_net": t["net"].sum(),
            "edge_per_dollar": t["net"].sum() / t["stake"].sum(),
            "win_rate": (t["net"] > 0).mean(),
            "liq_capped": int(t["liq_capped"].sum()),
            "unconverged": int((~t["converged"]).sum()),
            "mean_entry_lag_s": t["entry_lag_s"].mean(),
            "mean_hold_s": t["hold_s"].mean(),
        })
    return pd.DataFrame(rows)


# ── Markout decay curve ──────────────────────────────────────────────────────

def markout_curve(df: pd.DataFrame, ev: pd.DataFrame, bucket_s: float = 5.0):
    """Mean |fair − pm_mid| on each event's primary leg (largest fair move at
    the goal), bucketed by seconds since goal, averaged across events.
    Also returns each event's pre-goal baseline gap (−30..0 s) for reference."""
    gaps, baselines = [], []
    for fid, g in df.groupby("fixture_id"):
        g = g.reset_index(drop=True)
        for _, event in ev[ev["fixture_id"] == fid].iterrows():
            leg, pre = primary_leg(g, event)
            if leg is None:
                continue
            base = (pre[f"fair_{leg}"] - pre[f"pm_mid_{leg}"]).abs().mean()
            if np.isfinite(base):
                baselines.append(base)
            w = g[(g["ts_ms"] >= event["goal_ts"]) & (g["ts_ms"] <= event["window_end_ms"])]
            gap = (w[f"fair_{leg}"] - w[f"pm_mid_{leg}"]).abs()
            secs = (w["ts_ms"] - event["goal_ts"]) / 1000.0
            for s, v in zip(secs, gap):
                if np.isfinite(v):
                    gaps.append({"bucket": int(s // bucket_s) * bucket_s, "gap": v})
    gd = pd.DataFrame(gaps)
    curve = (gd.groupby("bucket")["gap"].agg(["mean", "count"]).reset_index()
             if not gd.empty else pd.DataFrame(columns=["bucket", "mean", "count"]))
    return curve, (float(np.mean(baselines)) if baselines else np.nan)


# ── Calibration ──────────────────────────────────────────────────────────────

def fetch_dashboard(offline: bool) -> dict:
    cache = OUT_DIR / "dashboard-data-cache.json"
    if offline:
        return json.loads(cache.read_text())
    with urllib.request.urlopen(DASHBOARD_URL, timeout=15) as resp:
        data = json.load(resp)
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    cache.write_text(json.dumps(data))
    return data


def calibration(df: pd.DataFrame, results: dict[int, str]):
    """Pool every (sample, leg) pair as a binary prediction against the
    settled 90-minute result. Returns decile reliability tables for our fair
    and for PM's mid on the identical sample set, plus Brier scores."""
    d = df[df["fixture_id"].isin(results)]
    recs = []
    for leg, res in zip(LEGS, ["Home", "Draw", "Away"]):
        sub = d[np.isfinite(d[f"fair_{leg}"]) & np.isfinite(d[f"pm_mid_{leg}"])]
        y = (sub["fixture_id"].map(results) == res).astype(float)
        recs.append(pd.DataFrame({
            "p_fair": sub[f"fair_{leg}"], "p_pm": sub[f"pm_mid_{leg}"], "y": y,
        }))
    pool = pd.concat(recs, ignore_index=True)
    if pool.empty:
        return None
    out = {"n": len(pool),
           "brier_fair": float(((pool["p_fair"] - pool["y"]) ** 2).mean()),
           "brier_pm": float(((pool["p_pm"] - pool["y"]) ** 2).mean()),
           "brier_base": float(((pool["y"].mean() - pool["y"]) ** 2).mean())}
    for src in ["fair", "pm"]:
        b = pd.cut(pool[f"p_{src}"], np.linspace(0, 1, 11), include_lowest=True)
        rel = pool.groupby(b, observed=True).agg(
            p_mean=(f"p_{src}", "mean"), obs=("y", "mean"), n=("y", "size"),
        ).reset_index(drop=True)
        out[f"rel_{src}"] = rel
    return out


# ── Plots ────────────────────────────────────────────────────────────────────

def _style_axes(ax):
    ax.set_facecolor(SURFACE)
    ax.grid(True, color=GRID, linewidth=0.75)
    ax.set_axisbelow(True)
    for side in ["top", "right", "left"]:
        ax.spines[side].set_visible(False)
    ax.spines["bottom"].set_color(BASELINE)
    ax.tick_params(colors=MUTED, labelsize=9)
    ax.xaxis.label.set_color(INK_SECONDARY)
    ax.yaxis.label.set_color(INK_SECONDARY)
    ax.title.set_color(INK)


def plot_decay(curve: pd.DataFrame, baseline: float, path: Path):
    import matplotlib
    matplotlib.use("Agg")
    import matplotlib.pyplot as plt
    fig, ax = plt.subplots(figsize=(8, 4.5), dpi=150)
    fig.patch.set_facecolor(SURFACE)
    _style_axes(ax)
    ax.plot(curve["bucket"], curve["mean"], color=SERIES_BLUE, linewidth=2,
            marker="o", markersize=5)
    if np.isfinite(baseline):
        ax.axhline(baseline, color=MUTED, linewidth=1.5, linestyle="--")
        ax.annotate(f"pre-goal baseline {baseline:.3f}", xy=(0.99, baseline),
                    xycoords=("axes fraction", "data"), xytext=(0, 5),
                    textcoords="offset points", ha="right", fontsize=9, color=MUTED)
    ax.set_xlabel("seconds since goal")
    ax.set_ylabel("mean |fair − PM mid|  (primary leg)")
    ax.set_title("Markout decay: fair-vs-Polymarket gap after goals")
    ax.set_ylim(bottom=0)
    fig.tight_layout()
    fig.savefig(path, facecolor=SURFACE)
    plt.close(fig)


def plot_event_timelines(df: pd.DataFrame, ev: pd.DataFrame, ll: pd.DataFrame, path: Path):
    """Small multiples: each goal's primary leg, ours vs Polymarket, −60..+180s
    around the detected score change — the who-moved-first picture."""
    import matplotlib
    matplotlib.use("Agg")
    import matplotlib.pyplot as plt
    events = list(ev.iterrows())
    if not events:
        return
    ncols = 3
    nrows = -(-len(events) // ncols)
    fig, axes = plt.subplots(nrows, ncols, figsize=(11, 2.6 * nrows), dpi=150,
                             squeeze=False)
    fig.patch.set_facecolor(SURFACE)
    for ax in axes.flat:
        ax.set_visible(False)
    for k, (_, event) in enumerate(events):
        ax = axes[k // ncols][k % ncols]
        ax.set_visible(True)
        _style_axes(ax)
        g = df[df["fixture_id"] == event["fixture_id"]]
        leg, _ = primary_leg(g.reset_index(drop=True), event)
        if leg is None:
            continue
        w = g[(g["ts_ms"] >= event["goal_ts"] - 60_000)
              & (g["ts_ms"] <= event["goal_ts"] + 180_000)]
        secs = (w["ts_ms"] - event["goal_ts"]) / 1000.0
        ax.plot(secs, w[f"fair_{leg}"], color=SERIES_BLUE, linewidth=2)
        ax.plot(secs, w[f"pm_mid_{leg}"], color=SERIES_AQUA, linewidth=2)
        ax.axvline(0, color=BASELINE, linewidth=1.5, linestyle="--")
        lead = ll[(ll["fixture_id"] == event["fixture_id"])
                  & (ll["goal_ts"] == event["goal_ts"])]
        lead_txt = (f"  PM lead {lead.iloc[0]['pm_lead_s']:+.0f}s"
                    if not lead.empty and np.isfinite(lead.iloc[0]["pm_lead_s"]) else "")
        sf, st = event["score_from"], event["score_to"]
        ax.set_title(f"{event['minute']}′ {sf[0]}-{sf[1]}→{st[0]}-{st[1]} "
                     f"{leg}{lead_txt}", fontsize=9, color=INK_SECONDARY)
        ax.tick_params(labelsize=7)
        if k == 0:
            ax.annotate("our fair", xy=(0.03, 0.9), xycoords="axes fraction",
                        fontsize=8, color=SERIES_BLUE)
            ax.annotate("PM mid", xy=(0.03, 0.78), xycoords="axes fraction",
                        fontsize=8, color=SERIES_AQUA)
    fig.suptitle("Primary leg around each goal (0 = sampled score change)",
                 color=INK, fontsize=11)
    fig.tight_layout(rect=(0, 0, 1, 0.97))
    fig.savefig(path, facecolor=SURFACE)
    plt.close(fig)


def plot_reliability(cal: dict, path: Path):
    import matplotlib
    matplotlib.use("Agg")
    import matplotlib.pyplot as plt
    fig, ax = plt.subplots(figsize=(6, 6), dpi=150)
    fig.patch.set_facecolor(SURFACE)
    _style_axes(ax)
    ax.plot([0, 1], [0, 1], color=BASELINE, linewidth=1.5, linestyle="--")
    ax.plot(cal["rel_fair"]["p_mean"], cal["rel_fair"]["obs"], color=SERIES_BLUE,
            linewidth=2, marker="o", markersize=7, label="our fair")
    ax.plot(cal["rel_pm"]["p_mean"], cal["rel_pm"]["obs"], color=SERIES_AQUA,
            linewidth=2, marker="s", markersize=7, label="Polymarket mid")
    # Direct labels at the last point of each series (aqua is sub-3:1 on the
    # light surface — labels are the relief, not decoration).
    for rel, color, name in [(cal["rel_fair"], SERIES_BLUE, "our fair"),
                             (cal["rel_pm"], SERIES_AQUA, "PM mid")]:
        last = rel.iloc[-1]
        ax.annotate(name, xy=(last["p_mean"], last["obs"]), xytext=(6, -4),
                    textcoords="offset points", fontsize=9, color=INK_SECONDARY)
    ax.legend(frameon=False, labelcolor=INK_SECONDARY, fontsize=9)
    ax.set_xlabel("predicted probability (decile mean)")
    ax.set_ylabel("observed outcome frequency")
    ax.set_title(f"Reliability — {cal['n']:,} (sample, leg) pairs")
    ax.set_xlim(0, 1)
    ax.set_ylim(0, 1)
    fig.tight_layout()
    fig.savefig(path, facecolor=SURFACE)
    plt.close(fig)


# ── Report ───────────────────────────────────────────────────────────────────

def _sweep_table(summary: pd.DataFrame) -> list[str]:
    lines = [
        "| latency | trades | staked | net P&L | edge/$1 | win rate | liq-capped | unconverged | mean hold |",
        "|--:|--:|--:|--:|--:|--:|--:|--:|--:|",
    ]
    for _, r in summary.iterrows():
        if r["trades"] == 0:
            lines.append(f"| {r['latency_s']:.0f}s | 0 | — | — | — | — | — | — | — |")
            continue
        lines.append(
            f"| {r['latency_s']:.0f}s | {r['trades']:.0f} | ${r['total_staked']:.0f} "
            f"| ${r['total_net']:+.2f} | {r['edge_per_dollar']*100:+.2f}¢ "
            f"| {r['win_rate']*100:.0f}% | {r['liq_capped']:.0f} "
            f"| {r['unconverged']:.0f} | {r['mean_hold_s']:.0f}s |")
    return lines


def write_report(df, ev, trades, summary, curve, baseline, cal, results, ll, out_dir):
    today = date.today().isoformat()
    tr_ev = tradable_events(ev)
    n_fixtures = df["fixture_id"].nunique()
    matches_with_events = tr_ev["fixture_id"].nunique() if not tr_ev.empty else 0
    lines = [
        f"# Polymarket markout report — {today}",
        "",
        f"- samples: **{len(df):,}** across **{n_fixtures}** fixtures "
        f"({df['ts_ms'].min()}–{df['ts_ms'].max()} ms epoch)",
        f"- score-change events: **{len(ev)}** "
        f"({(ev['kind'] == 'var').sum()} VAR/corrections, "
        f"{(~ev['in_running']).sum()} outside in-running, "
        f"{((ev['kind'] == 'goal') & ev['in_running'] & (ev['gap_s'] > MAX_DETECTION_GAP_S)).sum()} "
        f"dropped for detection gap > {MAX_DETECTION_GAP_S:.0f}s)",
        f"- tradable goal events: **{len(tr_ev)}** across {matches_with_events} matches; "
        f"median detection gap {tr_ev['gap_s'].median():.1f}s; "
        f"era split: {(tr_ev['era'] == 'pre-fix').sum()} pre-fix / "
        f"{(tr_ev['era'] == 'post-fix').sum()} post-fix (90-min semantics, 4969cec)"
        if not tr_ev.empty else "- tradable goal events: **0**",
        "",
        "## Latency sweep — taker at ask, exit at bid, "
        f"${STAKE_USD:.0f} stake (liquidity-capped)",
        "",
        "All events:",
        "",
        *_sweep_table(summary),
    ]
    post = trades[trades["era"] == "post-fix"] if not trades.empty else trades
    if not post.empty:
        lines += [
            "",
            "Post-fix events only (clean 90-minute fair semantics):",
            "",
            *_sweep_table(sweep_summary(post)),
        ]
    if ll is not None and not ll.empty:
        lead = ll["pm_lead_s"].dropna()
        lines += [
            "",
            "## Lead-lag: who reprices first",
            "",
            "t=0 is when the *sampled TxLINE score stat* changed — not the goal "
            "itself. Per event, first sample where each side moved >0.08 from "
            "its quiet reference (−150..−60s median), on the primary leg. "
            "**Positive PM lead = Polymarket repriced before our fair.** A "
            "move time of −58s/−60s is censored at the scan-window edge — the "
            "true lead is at least that large.",
            "",
            "| fixture | min | leg | era | our fair moved | PM moved | PM lead |",
            "|--|--:|--|--|--:|--:|--:|",
        ]
        for _, r in ll.iterrows():
            f = lambda v: f"{v:+.0f}s" if np.isfinite(v) else "—"
            lines.append(f"| {r['fixture_id']} | {r['minute']} | {r['leg']} "
                         f"| {r['era']} | {f(r['t_fair_s'])} | {f(r['t_pm_s'])} "
                         f"| {f(r['pm_lead_s'])} |")
        if len(lead):
            lines += [
                "",
                f"Median PM lead: **{lead.median():+.1f}s** · PM first on "
                f"**{(lead > 0).sum()}/{len(lead)}** events. Any event where PM "
                "moved at a negative time means the goal happened before our "
                "sampled score changed — the sweep's t=0 for that event is "
                "already late, and its edge is overstated in our favor.",
            ]
        lines += ["", f"![event timelines](event-timelines-{today}.png)"]
    # $-extrapolation at the fastest and slowest latency, per spec: sized to
    # be legible against PROJEKT.md §7.1's cost side.
    lines += ["", "## Extrapolation", ""]
    for _, r in summary.iterrows():
        if r["trades"] == 0 or matches_with_events == 0:
            continue
        per_match = r["total_net"] / matches_with_events
        lines.append(
            f"- at **{r['latency_s']:.0f}s** latency: ${per_match:+.2f}/match → "
            f"${per_match * n_fixtures:+.2f} over the {n_fixtures} sampled fixtures")
    lines += [
        "",
        "## Markout decay",
        "",
        f"![markout decay](markout-decay-{today}.png)",
        "",
        f"Pre-goal baseline |fair − PM mid| on the same legs: "
        f"**{baseline:.3f}**" if np.isfinite(baseline) else "",
    ]
    if cal:
        better = "ours" if cal["brier_fair"] < cal["brier_pm"] else "Polymarket's"
        lines += [
            "",
            "## Calibration (secondary)",
            "",
            f"Settled fixtures joined: **{len(results)}** · pooled (sample, leg) "
            f"pairs: **{cal['n']:,}**",
            "",
            f"| source | Brier ↓ |",
            f"|--|--:|",
            f"| our fair | **{cal['brier_fair']:.4f}** |",
            f"| Polymarket mid | {cal['brier_pm']:.4f} |",
            f"| base rate | {cal['brier_base']:.4f} |",
            "",
            f"{better.capitalize()} price is the better-calibrated predictor "
            "on this joined set (samples are heavily autocorrelated within a "
            "match — treat as directional, not significant).",
            "",
            f"![reliability](reliability-{today}.png)",
        ]
    lines += [
        "",
        "## Caveats",
        "",
        f"- Small sample: {len(tr_ev)} goal events / {matches_with_events} matches with events.",
        "- No Polymarket trading-fee model — unverified assumption, must be "
        "checked before any real money moves.",
        "- Top-of-book only: quoted depth beyond the best level is not sampled; "
        "size caps use the best level alone.",
        f"- Goal detection floor ≈ sampling gap (median "
        f"{tr_ev['gap_s'].median():.1f}s on tradable events)." if not tr_ev.empty
        else "- No tradable events.",
        "- Windows truncate at the next score change; unconverged trades exit "
        "mark-to-market at the window end and are counted above.",
        "- Calibration pools autocorrelated samples (same match, seconds apart) "
        "— no independence correction applied.",
        "",
        "*(gitignored internal analysis — see design spec in "
        "docs/superpowers/specs/)*",
    ]
    path = out_dir / f"markout-report-{today}.md"
    path.write_text("\n".join(l for l in lines if l is not None))
    return path


# ── Self-test ────────────────────────────────────────────────────────────────

def self_test():
    """Hand-built fixture: goal at t=100s, fair_home jumps 0.40→0.80 while PM
    home stays ask 0.60 / bid 0.55, converging to bid 0.79 at t=130s. At L=0
    entry ask 0.60 → net (0.79−0.60)×(50/0.60) = 15.8333. At L=10 the ask has
    moved to 0.70 → net (0.79−0.70)×(50/0.70) = 6.4286."""
    import tempfile
    t0 = 1_000_000_000
    rows = []
    def top(bid, ask):
        return {"bid": bid, "ask": ask, "bid_size": 1000.0, "ask_size": 1000.0}
    for k in range(0, 121):  # every 2s: t = 0..240s
        t = k * 2
        goal = t >= 100
        if not goal:
            fair = [0.40, 0.30, 0.30]
            home_top = top(0.39, 0.41)
        else:
            fair = [0.80, 0.12, 0.08]
            if t < 110:
                home_top = top(0.55, 0.60)
            elif t < 130:
                home_top = top(0.65, 0.70)
            else:
                home_top = top(0.79, 0.80)
        rows.append({
            "ts_ms": t0 + t * 1000, "fixture_id": 999, "minute": max(1, t // 60),
            "score": [1, 0] if goal else [0, 0], "in_running": True,
            "fair": fair, "half_spread": None,
            "pm": [(home_top["bid"] + home_top["ask"]) / 2, 0.30, 0.29],
            "pm_top": [home_top, top(0.29, 0.31), top(0.28, 0.30)],
        })
    with tempfile.TemporaryDirectory() as tmp:
        p = Path(tmp) / "pm-samples-synthetic.ndjson"
        p.write_text("\n".join(json.dumps(r) for r in rows))
        df = load_samples(Path(tmp))
        ev = detect_events(df)
        assert len(ev) == 1 and ev.iloc[0]["kind"] == "goal", ev
        assert ev.iloc[0]["gap_s"] == 2.0
        trades = run_sweep(df, tradable_events(ev))
        t0_trades = trades[(trades["latency_s"] == 0)]
        assert len(t0_trades) == 1, t0_trades          # only home leg qualifies
        tr = t0_trades.iloc[0]
        expect = (0.79 - 0.60) * (50.0 / 0.60)
        assert abs(tr["net"] - expect) < 1e-9, (tr["net"], expect)
        assert tr["converged"] and not tr["liq_capped"]
        t10 = trades[trades["latency_s"] == 10].iloc[0]
        expect10 = (0.79 - 0.70) * (50.0 / 0.70)
        assert abs(t10["net"] - expect10) < 1e-9, (t10["net"], expect10)
    print("self-test PASS — goal detection, entry/exit, and P&L match hand calc")


# ── Main ─────────────────────────────────────────────────────────────────────

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--self-test", action="store_true")
    ap.add_argument("--offline", action="store_true",
                    help="use cached dashboard JSON instead of fetching")
    ap.add_argument("--data", type=Path, default=DATA_DIR)
    ap.add_argument("--out", type=Path, default=OUT_DIR)
    args = ap.parse_args()

    if args.self_test:
        self_test()
        return

    args.out.mkdir(parents=True, exist_ok=True)
    df = load_samples(args.data)
    print(f"loaded {len(df):,} samples, {df['fixture_id'].nunique()} fixtures")

    ev = detect_events(df)
    tr_ev = tradable_events(ev)
    print(f"{len(ev)} score-change events, {len(tr_ev)} tradable goals")

    trades = run_sweep(df, tr_ev)
    summary = sweep_summary(trades)
    print(summary.to_string(index=False))

    curve, baseline = markout_curve(df, tr_ev)
    today = date.today().isoformat()
    if not curve.empty:
        plot_decay(curve, baseline, args.out / f"markout-decay-{today}.png")

    ll = lead_lag(df, tr_ev)
    if not ll.empty:
        print(f"lead-lag: median PM lead {ll['pm_lead_s'].median():+.1f}s, "
              f"PM first on {(ll['pm_lead_s'] > 0).sum()}/{ll['pm_lead_s'].notna().sum()}")
        plot_event_timelines(df, tr_ev, ll, args.out / f"event-timelines-{today}.png")

    results = {}
    cal = None
    try:
        dash = fetch_dashboard(args.offline)
        results = {h["fixture_id"]: h["result"] for h in dash.get("history", [])}
        sampled = set(df["fixture_id"].unique())
        results = {k: v for k, v in results.items() if k in sampled}
        print(f"settled results joined: {len(results)} fixtures")
        if results:
            cal = calibration(df, results)
            if cal:
                plot_reliability(cal, args.out / f"reliability-{today}.png")
    except Exception as e:
        print(f"calibration skipped — dashboard fetch failed: {e}", file=sys.stderr)

    path = write_report(df, ev, trades, summary, curve, baseline, cal, results, ll, args.out)
    print(f"report: {path}")


if __name__ == "__main__":
    main()
