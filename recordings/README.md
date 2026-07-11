# Recorded match data

This directory contains raw TxLINE Server-Sent Events (SSE), captured as an
append-only market and match timeline. The committed sample lets an analyst
inspect the original provider messages, reproduce the bot's input, and align
price changes with on-pitch events without access to the live feed.

## Dataset at a glance

| Item | Value |
|---|---:|
| File | `18172280_Netherlands_vs_Morocco.ndjson` |
| Fixture ID | `18172280` |
| Match | Netherlands vs Morocco, round of 32 |
| Outcome | 1–1 after regulation; Morocco won the shootout 3–2 |
| Coverage | Prematch, regulation, extra time, penalties, finalisation |
| Capture window | 2026-06-29 18:30:18 UTC → 2026-06-30 03:58:23 UTC |
| Kickoff | 2026-06-30 00:00 UTC |
| File size | 32.7 MB |
| Total rows | 78,078 |
| Odds rows | 76,652 |
| Score/event rows | 1,426 |

The filename convention is:

```text
<FixtureId>_<Participant1>_vs_<Participant2>.ndjson
```

## File format: NDJSON

The recording is **newline-delimited JSON**, not one large JSON array. Every
line is a complete JSON object and can be processed independently. This makes
the file suitable for streaming tools and avoids loading the whole recording
into memory.

Each row has the same small envelope:

```json
{
  "stream": "odds",
  "ts": 1782757820230,
  "data": {
    "FixtureId": 18172280,
    "Ts": 1782757820153,
    "SuperOddsType": "1X2_PARTICIPANT_RESULT",
    "InRunning": false,
    "PriceNames": ["part1", "draw", "part2"],
    "Prices": [2419, 3260, 3572]
  }
}
```

| Envelope field | Type | Meaning |
|---|---|---|
| `stream` | string | `odds` for market updates or `scores` for match events |
| `ts` | integer | Local recorder receipt time, Unix epoch **milliseconds** |
| `data` | object | Original TxLINE payload, preserved without normalization |
| `data.Ts` | integer | Provider event time, Unix epoch **milliseconds** |

Use `data.Ts` to build the economic/event timeline. Use the outer `ts` to
study delivery latency or to reproduce exactly what the recorder knew at a
given moment. In this sample, `ts - data.Ts` has a median of 157 ms and a 95th
percentile of 521 ms.

Rows are stored in receipt order. The payload is deliberately raw: fields are
optional, their shape depends on the stream and action, and provider revisions
are not removed.

## Stream 1: `odds`

An `odds` row is one update for one market. The sample contains three market
families:

| `SuperOddsType` | Rows | Typical outcomes |
|---|---:|---|
| `ASIANHANDICAP_PARTICIPANT_GOALS` | 35,203 | `part1`, `part2` |
| `OVERUNDER_PARTICIPANT_GOALS` | 34,520 | `over`, `under` |
| `1X2_PARTICIPANT_RESULT` | 6,929 | `part1`, `draw`, `part2` |

Important fields:

| Field | Meaning |
|---|---|
| `FixtureId` | Stable match identifier |
| `MessageId` | Provider message identifier; do not assume it is globally unique |
| `Ts` | Provider timestamp in milliseconds |
| `Bookmaker`, `BookmakerId` | Source/consensus series identifier |
| `SuperOddsType` | Market family |
| `MarketParameters` | Line or threshold, e.g. `line=2.25`; often `null` for 1X2 |
| `MarketPeriod` | Period scope; `null` means full match, while values such as `half=1` are period-specific |
| `InRunning` | `false` prematch, `true` in play |
| `PriceNames` | Labels corresponding positionally to `Prices` |
| `Prices` | Decimal odds multiplied by 1000 |
| `Pct` | Provider percentage strings; may contain `"NA"` |

### Decoding prices

Always zip `PriceNames` with `Prices`; do not rely on a fixed array position.
Divide each raw price by 1000:

```text
part1 = 2419 / 1000 = 2.419
draw  = 3260 / 1000 = 3.260
part2 = 3572 / 1000 = 3.572
```

The trading engine uses only full-match 1X2 rows:

```text
SuperOddsType == "1X2_PARTICIPANT_RESULT"
MarketPeriod  == null
```

The recording intentionally retains every other market so analysts can study
totals, handicap curves, market consistency, and cross-market reaction times.

## Stream 2: `scores`

A `scores` row is a match-state or play-by-play update. It includes possession,
shots, corners, cards, goals, substitutions, clock/status changes, extra time,
shootout attempts, and the final result.

Selected raw action counts illustrate the available granularity:

| `Action` | Rows | `Action` | Rows |
|---|---:|---|---:|
| `attack_possession` | 337 | `safe_possession` | 312 |
| `danger_possession` | 134 | `high_danger_possession` | 73 |
| `possession` | 119 | `throw_in` | 94 |
| `free_kick` | 74 | `possible` | 34 |
| `corner` | 28 | `shot` | 26 |
| `penalty_outcome` | 25 | `substitution` | 19 |
| `goal` | 6 | `yellow_card` | 3 |
| `game_finalised` | 1 |  |  |

A compact kickoff event looks like this:

```json
{
  "stream": "scores",
  "ts": 1782781207431,
  "data": {
    "FixtureId": 18172280,
    "Ts": 1782781207342,
    "Seq": 17,
    "Action": "kickoff",
    "StatusId": 2,
    "Participant1IsHome": true,
    "Clock": {"Running": true, "Seconds": 0},
    "Stats": {}
  }
}
```

Important fields:

| Field | Meaning |
|---|---|
| `Seq` | Provider sequence number; unique and increasing in this sample |
| `Action` | Event type, e.g. `shot`, `corner`, `goal`, `penalty_outcome`, `game_finalised` |
| `Clock.Seconds` | Match clock in seconds; divide by 60 for the displayed minute |
| `StatusId` | Provider match phase/status code |
| `Participant` | Participant number associated with the action |
| `Participant1IsHome` | Use this to orient participant 1/2 as home/away |
| `Stats` | Cumulative numeric statistic map; keys `"1"` and `"2"` are the goal counters used by the engine |
| `Score` | Structured period breakdown (`H1`, `H2`, `ET1`, `PE`, `Total`) |
| `Data` | Action-specific details, e.g. penalty outcome or amendment payload |
| `Confirmed`, `PossibleEvent` | Provider event-quality/status flags when present |

The engine groups observed `StatusId` values as follows:

| Engine phase | Observed `StatusId` |
|---|---|
| Regulation | all ordinary values, including 1–4 |
| Extra time | 6–9 |
| Penalties | 11–13 |

### Score authority and corrections

Do **not** infer the final score by counting rows where `Action == "goal"`.
The raw feed also contains `possible`, `action_amend`, and
`action_discarded` messages, and cumulative counters can temporarily retain a
reversed event.

Recommended interpretation:

1. Use `Stats["1"]` and `Stats["2"]` for the live score timeline used by the
   engine.
2. Apply action amendments/discards if reconstructing play-by-play semantics.
3. At `game_finalised`, treat `Score.Participant*.Total` as the official match
   score.
4. Use `H1 + H2` for regulation-only settlement; extra-time fields do not
   belong to 90-minute 1X2 or O/U markets.
5. Read `Score.Participant*.PE.Goals` separately for the penalty shootout.

In this sample the final payload records:

```text
Regulation: Netherlands 1–1 Morocco
Shootout:   Netherlands 2–3 Morocco
```

## Suggested analytical model

For tabular work, normalize the raw file into two long tables.

### `odds_updates`

One row per outcome after exploding `PriceNames` and `Prices`:

```text
receipt_ts, provider_ts, fixture_id, market_type, market_parameters,
market_period, in_running, outcome, decimal_odds, pct
```

### `match_events`

One row per score-stream message:

```text
receipt_ts, provider_ts, fixture_id, seq, action, participant,
clock_seconds, status_id, stats_json, score_json, data_json
```

Keep both timestamps. Preserve `Stats`, `Score`, and `Data` as JSON until the
specific analysis determines which nested fields it needs.

## Quick-start recipes

### Inspect stream sizes with `jq`

```bash
jq -r '.stream' recordings/18172280_Netherlands_vs_Morocco.ndjson \
  | sort | uniq -c
```

### Extract full-match 1X2 updates

```bash
jq -c '
  select(
    .stream == "odds" and
    .data.SuperOddsType == "1X2_PARTICIPANT_RESULT" and
    .data.MarketPeriod == null
  )
' recordings/18172280_Netherlands_vs_Morocco.ndjson
```

### Extract goals and finalisation

```bash
jq -c '
  select(
    .stream == "scores" and
    (.data.Action == "goal" or .data.Action == "game_finalised")
  ) |
  {provider_ts: .data.Ts, seq: .data.Seq, action: .data.Action,
   clock: .data.Clock.Seconds, participant: .data.Participant,
   stats: .data.Stats, score: .data.Score}
' recordings/18172280_Netherlands_vs_Morocco.ndjson
```

### Load into pandas

```python
import pandas as pd

path = "recordings/18172280_Netherlands_vs_Morocco.ndjson"
rows = pd.read_json(path, lines=True)

odds = pd.json_normalize(rows.loc[rows["stream"] == "odds", "data"])
scores = pd.json_normalize(rows.loc[rows["stream"] == "scores", "data"])

full_match_1x2 = odds[
    odds["SuperOddsType"].eq("1X2_PARTICIPANT_RESULT")
    & odds["MarketPeriod"].isna()
].copy()
```

## Replay the match

The same file can drive the production engine deterministically:

```bash
cargo run --release -p bot -- \
  --replay recordings/18172280_Netherlands_vs_Morocco.ndjson \
  --replay-speed 100 \
  --skip-prematch
```

The dashboard is then available at `http://localhost:3000`.

- `--replay-speed 0` processes the recording with no pacing.
- `--replay-speed 1` uses recorded inter-event timing; individual idle gaps
  are capped at five seconds.
- `--replay-speed 100` is convenient for analysis/demo work.
- `--skip-prematch` warms the model instantly up to kickoff, then starts
  paced replay.

## Data-quality notes

- This is raw provider data, not a curated event table.
- Fields may be missing or `null` depending on market/action type.
- A provider identifier can be reused or revised; retain timestamps and source
  sequence information rather than deduplicating on one field blindly.
- Reconnects can repeat messages in future captures. For scores, prefer
  `(FixtureId, Seq)`; for odds, use a composite including `FixtureId`,
  `MessageId`, and `Ts` if deduplication is required.
- Preserve receipt order for replay, even if an analytical view is later sorted
  by provider time.
- `Pct` is a string and may be `"NA"`; parse it defensively.
- Numeric `Stats` keys are provider-specific. Document any additional mappings
  before treating them as stable analytical columns.
- Do not use the observed `GameState: "scheduled"` value as the match phase;
  use `StatusId`, `Clock`, and `InRunning` instead.

Only this complete match and this README are committed. Other fixture files,
tail-state files, and `analytics/` Polymarket samples are runtime artifacts; the
full tournament archive is stored separately and backed up by
`scripts/backup.sh`.
