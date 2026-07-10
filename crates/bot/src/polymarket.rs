//! Read-only Polymarket price feed — the cross-venue divergence radar.
//!
//! For every TxLINE fixture we resolve the matching Polymarket event (their
//! World Cup match slugs are deterministic: `fifwc-<fifa3>-<fifa3>-<date>`)
//! and poll the CLOB midpoints of its three binary markets (home win /
//! draw / away win). The dashboard shows our TxLINE-calibrated fair value
//! against the venue's live mid: when they diverge, that gap is a real,
//! measurable mispricing on a real market — not simulated flow.
//!
//! Strictly market data: no wallet, no orders, nothing signed.

use std::collections::HashMap;

use serde::Deserialize;

use crate::error::BotError;

/// FIFA three-letter codes for the 2026 World Cup field (plus the odd
/// friendly participant TxLINE carries). Keyed by TxLINE participant name.
fn fifa_code(team: &str) -> Option<&'static str> {
    Some(match team {
        "Algeria" => "alg",
        "Argentina" => "arg",
        "Australia" => "aus",
        "Austria" => "aut",
        "Belgium" => "bel",
        "Bolivia" => "bol",
        "Bosnia & Herzegovina" => "bih",
        "Brazil" => "bra",
        "Canada" => "can",
        "Cape Verde" => "cpv",
        "Chile" => "chi",
        "Colombia" => "col",
        "Congo DR" => "cod",
        "Costa Rica" => "crc",
        "Croatia" => "cro",
        "Curacao" => "cuw",
        "Czechia" => "cze",
        "Ecuador" => "ecu",
        "Egypt" => "egy",
        "England" => "eng",
        "France" => "fra",
        "Germany" => "ger",
        "Ghana" => "gha",
        "Haiti" => "hai",
        "Iran" => "irn",
        "Italy" => "ita",
        "Ivory Coast" => "civ",
        "Japan" => "jpn",
        "Jordan" => "jor",
        "Mexico" => "mex",
        "Morocco" => "mar",
        "Netherlands" => "ned",
        "New Zealand" => "nzl",
        "Norway" => "nor",
        "Panama" => "pan",
        "Paraguay" => "par",
        "Portugal" => "por",
        "Qatar" => "qat",
        "Saudi Arabia" => "ksa",
        "Scotland" => "sco",
        "Senegal" => "sen",
        "South Africa" => "rsa",
        "South Korea" => "kor",
        "Spain" => "esp",
        "Switzerland" => "sui",
        "Tunisia" => "tun",
        "USA" => "usa",
        "Uruguay" => "uru",
        "Uzbekistan" => "uzb",
        _ => return None,
    })
}

/// A resolved Polymarket match event: the CLOB "Yes" token of each of the
/// three binary markets, in our leg order.
#[derive(Debug, Clone)]
pub struct PolyMarketRef {
    pub slug: String,
    pub home_token: String,
    pub draw_token: String,
    pub away_token: String,
}

/// Best bid/ask of one leg's book with the sizes resting at them — what a
/// real fill would actually pay, as opposed to the midpoint.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct TopOfBook {
    pub bid: f64,
    pub ask: f64,
    pub bid_size: f64,
    pub ask_size: f64,
}

/// One sample of the venue's prices, [0,1] probabilities.
#[derive(Debug, Clone, Copy)]
pub struct PolyPrices {
    pub home: f64,
    pub draw: f64,
    pub away: f64,
    /// Wall-clock sample time (ms since epoch).
    pub sampled_at_ms: u64,
    /// Top of book per leg [home, draw, away] — `None` when a side of the
    /// book was empty and the mid came from the midpoint endpoint instead.
    pub tops: [Option<TopOfBook>; 3],
}

/// Civil date (y, m, d) from ms since epoch — valid 1970..2099.
fn civil_date(ts_ms: i64) -> (i64, usize, i64) {
    let days = ts_ms / 86_400_000;
    let mut y = 1970i64;
    let mut rem = days;
    loop {
        let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
        let len = if leap { 366 } else { 365 };
        if rem < len {
            break;
        }
        rem -= len;
        y += 1;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let months = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut m = 0usize;
    while rem >= months[m] {
        rem -= months[m];
        m += 1;
    }
    (y, m + 1, rem + 1)
}

/// Candidate event slugs for a fixture. A kickoff near midnight UTC can put
/// the slug's date a day off from the fixture's own — try the ±1 window.
pub fn slug_candidates(home: &str, away: &str, start_ms: i64) -> Vec<String> {
    let (Some(h), Some(a)) = (fifa_code(home), fifa_code(away)) else {
        return Vec::new();
    };
    let day = 86_400_000i64;
    [start_ms, start_ms - day, start_ms + day]
        .iter()
        .map(|ts| {
            let (y, m, d) = civil_date(*ts);
            format!("fifwc-{h}-{a}-{y:04}-{m:02}-{d:02}")
        })
        .collect()
}

#[derive(Deserialize)]
struct GammaEvent {
    #[serde(default)]
    markets: Vec<GammaMarket>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GammaMarket {
    #[serde(default)]
    question: String,
    /// JSON-encoded array string, e.g. `"[\"tokenYes\",\"tokenNo\"]"`.
    #[serde(default)]
    clob_token_ids: String,
    #[serde(default)]
    closed: bool,
}

/// Resolves a fixture to its Polymarket event by trying candidate slugs.
pub async fn resolve_market(
    http: &reqwest::Client,
    gamma_url: &str,
    home: &str,
    away: &str,
    start_ms: i64,
) -> Result<Option<PolyMarketRef>, BotError> {
    for slug in slug_candidates(home, away, start_ms) {
        let url = format!("{gamma_url}/events?slug={slug}");
        let events: Vec<GammaEvent> = http
            .get(&url)
            .send()
            .await
            .map_err(|e| BotError::Trading(format!("gamma: {e}")))?
            .error_for_status()
            .map_err(|e| BotError::Trading(format!("gamma status: {e}")))?
            .json()
            .await
            .map_err(|e| BotError::Trading(format!("gamma parse: {e}")))?;
        let Some(event) = events.into_iter().next() else {
            continue;
        };

        let mut home_token = None;
        let mut draw_token = None;
        let mut away_token = None;
        for m in &event.markets {
            if m.closed {
                continue;
            }
            let yes = serde_json::from_str::<Vec<String>>(&m.clob_token_ids)
                .ok()
                .and_then(|t| t.into_iter().next());
            let Some(yes) = yes else { continue };
            let q = m.question.to_lowercase();
            if q.contains("draw") {
                draw_token = Some(yes);
            } else if q.contains(&format!("will {} win", home.to_lowercase())) {
                home_token = Some(yes);
            } else if q.contains(&format!("will {} win", away.to_lowercase())) {
                away_token = Some(yes);
            }
        }
        if let (Some(h), Some(d), Some(a)) = (home_token, draw_token, away_token) {
            return Ok(Some(PolyMarketRef {
                slug,
                home_token: h,
                draw_token: d,
                away_token: a,
            }));
        }
    }
    Ok(None)
}

#[derive(Deserialize)]
struct MidResponse {
    mid: String,
}

async fn fetch_mid(http: &reqwest::Client, clob_url: &str, token: &str) -> Result<f64, BotError> {
    let url = format!("{clob_url}/midpoint");
    let resp: MidResponse = http
        .get(&url)
        .query(&[("token_id", token)])
        .send()
        .await
        .map_err(|e| BotError::Trading(format!("clob: {e}")))?
        .error_for_status()
        .map_err(|e| BotError::Trading(format!("clob status: {e}")))?
        .json()
        .await
        .map_err(|e| BotError::Trading(format!("clob parse: {e}")))?;
    parse_probability(&resp.mid, "mid")
}

fn parse_probability(value: &str, field: &str) -> Result<f64, BotError> {
    let value = value
        .parse::<f64>()
        .map_err(|e| BotError::Trading(format!("bad {field}: {e}")))?;
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(BotError::Trading(format!("bad {field}: {value}")));
    }
    Ok(value)
}

#[derive(Deserialize)]
struct BookResponse {
    #[serde(default)]
    bids: Vec<BookLevel>,
    #[serde(default)]
    asks: Vec<BookLevel>,
}

#[derive(Deserialize)]
struct BookLevel {
    price: String,
    size: String,
}

/// Best level of a side, chosen by price (no ordering assumption): highest
/// bid, lowest ask.
fn best_level(levels: &[BookLevel], want_max: bool) -> Option<(f64, f64)> {
    levels
        .iter()
        .filter_map(|l| {
            let price = parse_probability(&l.price, "book price").ok()?;
            let size = l.size.parse::<f64>().ok()?;
            (size.is_finite() && size > 0.0).then_some((price, size))
        })
        .fold(None, |best: Option<(f64, f64)>, cur| match best {
            None => Some(cur),
            Some(b) if (want_max && cur.0 > b.0) || (!want_max && cur.0 < b.0) => Some(cur),
            keep => keep,
        })
}

/// One leg's price: mid derived from the book's best bid/ask (a real fill
/// pays the ask, not the mid — markout analysis needs both), falling back
/// to the midpoint endpoint when a side of the book is empty.
async fn fetch_leg(
    http: &reqwest::Client,
    clob_url: &str,
    token: &str,
) -> Result<(f64, Option<TopOfBook>), BotError> {
    let url = format!("{clob_url}/book");
    let book: BookResponse = http
        .get(&url)
        .query(&[("token_id", token)])
        .send()
        .await
        .map_err(|e| BotError::Trading(format!("clob book: {e}")))?
        .error_for_status()
        .map_err(|e| BotError::Trading(format!("clob book status: {e}")))?
        .json()
        .await
        .map_err(|e| BotError::Trading(format!("clob book parse: {e}")))?;

    let bid = best_level(&book.bids, true);
    let ask = best_level(&book.asks, false);
    match (bid, ask) {
        (Some((b, bs)), Some((a, asz))) if b <= a => Ok((
            (b + a) / 2.0,
            Some(TopOfBook {
                bid: b,
                ask: a,
                bid_size: bs,
                ask_size: asz,
            }),
        )),
        (Some((b, _)), Some((a, _))) => Err(BotError::Trading(format!(
            "crossed CLOB book for token {token}: bid {b} > ask {a}"
        ))),
        _ => Ok((fetch_mid(http, clob_url, token).await?, None)),
    }
}

/// Current venue prices for all three legs.
pub async fn fetch_prices(
    http: &reqwest::Client,
    clob_url: &str,
    market: &PolyMarketRef,
) -> Result<PolyPrices, BotError> {
    let ((home, top_h), (draw, top_d), (away, top_a)) = tokio::try_join!(
        fetch_leg(http, clob_url, &market.home_token),
        fetch_leg(http, clob_url, &market.draw_token),
        fetch_leg(http, clob_url, &market.away_token),
    )?;
    Ok(PolyPrices {
        home,
        draw,
        away,
        sampled_at_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        tops: [top_h, top_d, top_a],
    })
}

/// One joined analytics record: our engine's view and the venue's, at the
/// same instant. Appended per poll to a daily NDJSON file — venue prices
/// can't be re-fetched later, so this is the raw dataset for markout /
/// latency-edge analysis toward live deployment.
#[derive(Debug, serde::Serialize)]
pub struct AnalyticsSample {
    pub ts_ms: u64,
    pub fixture_id: i64,
    pub minute: u32,
    pub score: (u8, u8),
    pub in_running: bool,
    /// Our fair value [home, draw, away] — absent pre-match / not quoting.
    pub fair: Option<[f64; 3]>,
    pub half_spread: Option<f64>,
    /// Venue midpoints [home, draw, away].
    pub pm: [f64; 3],
    /// Top of book per leg — real bid/ask with resting sizes. Without it,
    /// mid-to-mid markout overstates capturable edge (a real fill crosses
    /// the spread), risking a false GO on the real-money gate.
    pub pm_top: [Option<TopOfBook>; 3],
}

/// Appends one sample to `<dir>/pm-samples-<YYYY-MM-DD>.ndjson`.
pub fn append_sample(dir: &str, sample: &AnalyticsSample) -> Result<(), BotError> {
    use std::io::Write as _;
    std::fs::create_dir_all(dir)?;
    let (y, m, d) = civil_date(sample.ts_ms as i64);
    let path = format!("{dir}/pm-samples-{y:04}-{m:02}-{d:02}.ndjson");
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    let line = serde_json::to_string(sample)
        .map_err(|e| BotError::Trading(format!("sample encode: {e}")))?;
    writeln!(f, "{line}")?;
    Ok(())
}

/// Fixture metadata needed for market resolution, from the TxLINE snapshot.
#[derive(Debug, Clone)]
pub struct FixtureMeta {
    pub home: String,
    pub away: String,
    pub start_ms: i64,
}

pub type SharedFixtureMeta = std::sync::Arc<std::sync::RwLock<HashMap<i64, FixtureMeta>>>;

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_slug_candidates_use_fifa_codes_and_date_window() {
        // Mexico vs England, kickoff 2026-07-05 16:00 UTC.
        let start_ms = 1783267200000i64;
        let slugs = slug_candidates("Mexico", "England", start_ms);
        assert_eq!(slugs[0], "fifwc-mex-eng-2026-07-05");
        assert!(slugs.contains(&"fifwc-mex-eng-2026-07-04".to_string()));
        assert!(slugs.contains(&"fifwc-mex-eng-2026-07-06".to_string()));
    }

    #[test]
    fn test_unknown_team_yields_no_candidates() {
        assert!(slug_candidates("Narnia", "England", 1783094400000).is_empty());
    }

    #[test]
    fn test_analytics_sample_appends_daily_ndjson() {
        let dir = "/tmp/test_pm_samples";
        let _ = std::fs::remove_dir_all(dir);
        let sample = AnalyticsSample {
            ts_ms: 1783267200000, // 2026-07-05 16:00 UTC
            fixture_id: 1,
            minute: 12,
            score: (1, 0),
            in_running: true,
            fair: Some([0.5, 0.3, 0.2]),
            half_spread: Some(0.02),
            pm: [0.45, 0.32, 0.23],
            pm_top: [
                Some(TopOfBook {
                    bid: 0.44,
                    ask: 0.46,
                    bid_size: 5000.0,
                    ask_size: 7000.0,
                }),
                None,
                Some(TopOfBook {
                    bid: 0.22,
                    ask: 0.24,
                    bid_size: 900.0,
                    ask_size: 1200.0,
                }),
            ],
        };
        append_sample(dir, &sample).unwrap();
        append_sample(dir, &sample).unwrap();
        let content =
            std::fs::read_to_string(format!("{dir}/pm-samples-2026-07-05.ndjson")).unwrap();
        assert_eq!(content.lines().count(), 2);
        let parsed: serde_json::Value =
            serde_json::from_str(content.lines().next().unwrap()).unwrap();
        assert_eq!(parsed["pm"][0], 0.45);
        assert_eq!(parsed["score"][0], 1);
        assert_eq!(parsed["pm_top"][0]["ask"], 0.46);
        assert_eq!(parsed["pm_top"][0]["ask_size"], 7000.0);
        assert!(parsed["pm_top"][1].is_null());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_best_level_ignores_ordering() {
        // No assumption about how the venue sorts levels: best bid is the
        // highest price, best ask the lowest, whatever the array order.
        let bids = vec![
            BookLevel {
                price: "0.30".into(),
                size: "100".into(),
            },
            BookLevel {
                price: "0.31".into(),
                size: "57".into(),
            },
            BookLevel {
                price: "0.29".into(),
                size: "200".into(),
            },
        ];
        let asks = vec![
            BookLevel {
                price: "0.34".into(),
                size: "44".into(),
            },
            BookLevel {
                price: "0.32".into(),
                size: "122".into(),
            },
        ];
        assert_eq!(best_level(&bids, true), Some((0.31, 57.0)));
        assert_eq!(best_level(&asks, false), Some((0.32, 122.0)));
        assert_eq!(best_level(&[], true), None);
    }

    #[test]
    fn test_best_level_rejects_invalid_prices_and_sizes() {
        let levels = vec![
            BookLevel {
                price: "NaN".into(),
                size: "100".into(),
            },
            BookLevel {
                price: "1.1".into(),
                size: "100".into(),
            },
            BookLevel {
                price: "0.4".into(),
                size: "0".into(),
            },
            BookLevel {
                price: "0.3".into(),
                size: "-2".into(),
            },
            BookLevel {
                price: "0.25".into(),
                size: "12".into(),
            },
        ];
        assert_eq!(best_level(&levels, true), Some((0.25, 12.0)));
    }

    #[test]
    fn test_probability_parser_rejects_non_finite_and_out_of_range_values() {
        assert_eq!(parse_probability("0.42", "price").unwrap(), 0.42);
        for invalid in ["NaN", "inf", "-0.01", "1.01", "not-a-number"] {
            assert!(
                parse_probability(invalid, "price").is_err(),
                "accepted {invalid}"
            );
        }
    }

    #[test]
    fn test_fifa_codes_cover_current_txline_fixture_names() {
        for team in [
            "USA",
            "Bosnia & Herzegovina",
            "Cape Verde",
            "Ivory Coast",
            "Congo DR",
            "Switzerland",
            "South Korea",
            "Czechia",
        ] {
            assert!(fifa_code(team).is_some(), "missing FIFA code for {team}");
        }
    }
}
