# Venue-shock trigger backtest — 2026-07-10

- joined samples: **38,451** across **10** fixtures
- trigger: PM mid jump ≥ θ vs the sample ~30s back, on any leg, while our fair moved ≤ 0.03; PM top-of-book spread ≤ 0.05 on that leg
- shock ends when fair moves ≥ 0.75·θ from its fire-time level or after 120s; 30s refractory; false positive = no score change within 150s

## θ = 0.05

- score-change events: **15** · covered: **13** (87%) · median early warning: **72s**
- fires: 29 · false: 16 (55%)
- in-play time shocked: 6.2% (protective 1.0% / false 5.2%)

## θ = 0.08

- score-change events: **15** · covered: **11** (73%) · median early warning: **74s**
- fires: 23 · false: 12 (52%)
- in-play time shocked: 5.4% (protective 1.1% / false 4.3%)

| fixture | score change | trigger |
|--|--|--|
| Australia_vs_Egypt | 0-0 -> 0-1 | fired **78s early** |
| Australia_vs_Egypt | 0-1 -> 1-1 | fired **70s early** |
| Colombia_vs_Ghana | 0-0 -> 1-0 | fired **76s early** |
| Brazil_vs_Norway | 0-0 -> 0-1 | fired **50s early** |
| Brazil_vs_Norway | 0-1 -> 0-0 | missed |
| Brazil_vs_Norway | 0-0 -> 0-1 | fired **80s early** |
| Brazil_vs_Norway | 0-1 -> 0-2 | fired **74s early** |
| Brazil_vs_Norway | 0-2 -> 1-2 | missed |
| Mexico_vs_England | 0-0 -> 0-1 | fired **72s early** |
| Mexico_vs_England | 0-1 -> 0-2 | fired **76s early** |
| Mexico_vs_England | 0-2 -> 1-2 | fired **60s early** |
| Mexico_vs_England | 1-2 -> 1-3 | missed |
| Mexico_vs_England | 1-3 -> 2-3 | missed |
| 18209181 | 0-0 -> 1-0 | fired **112s early** |
| 18209181 | 1-0 -> 2-0 | fired **70s early** |

## θ = 0.1

- score-change events: **15** · covered: **11** (73%) · median early warning: **74s**
- fires: 21 · false: 10 (48%)
- in-play time shocked: 4.8% (protective 1.1% / false 3.7%)

*t=0 for each goal is when the sampled TxLINE score stat changed — the same (late) clock the engine itself lives on, so 'early' here is real protection time the engine would otherwise spend quoting stale.*
