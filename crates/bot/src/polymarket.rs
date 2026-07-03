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
        "Algeria" => "alg", "Argentina" => "arg", "Australia" => "aus",
        "Austria" => "aut", "Belgium" => "bel", "Bolivia" => "bol",
        "Bosnia & Herzegovina" => "bih", "Brazil" => "bra", "Canada" => "can",
        "Cape Verde" => "cpv", "Chile" => "chi", "Colombia" => "col",
        "Congo DR" => "cod", "Costa Rica" => "crc", "Croatia" => "cro",
        "Curacao" => "cuw", "Czechia" => "cze", "Ecuador" => "ecu",
        "Egypt" => "egy", "England" => "eng", "France" => "fra",
        "Germany" => "ger", "Ghana" => "gha", "Haiti" => "hai",
        "Iran" => "irn", "Italy" => "ita", "Ivory Coast" => "civ",
        "Japan" => "jpn", "Jordan" => "jor", "Mexico" => "mex",
        "Morocco" => "mar", "Netherlands" => "ned", "New Zealand" => "nzl",
        "Norway" => "nor", "Panama" => "pan", "Paraguay" => "par",
        "Portugal" => "por", "Qatar" => "qat", "Saudi Arabia" => "ksa",
        "Scotland" => "sco", "Senegal" => "sen", "South Africa" => "rsa",
        "South Korea" => "kor", "Spain" => "esp", "Switzerland" => "sui",
        "Tunisia" => "tun", "USA" => "usa", "Uruguay" => "uru",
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

/// One sample of the venue's midpoints, [0,1] probabilities.
#[derive(Debug, Clone, Copy)]
pub struct PolyPrices {
    pub home: f64,
    pub draw: f64,
    pub away: f64,
    /// Wall-clock sample time (ms since epoch).
    pub sampled_at_ms: u64,
}

/// Candidate event slugs for a fixture. A kickoff near midnight UTC can put
/// the slug's date a day off from the fixture's own — try the ±1 window.
pub fn slug_candidates(home: &str, away: &str, start_ms: i64) -> Vec<String> {
    let (Some(h), Some(a)) = (fifa_code(home), fifa_code(away)) else { return Vec::new() };
    let day = 86_400_000i64;
    [start_ms, start_ms - day, start_ms + day].iter().map(|ts| {
        let days = ts / day;
        // civil date from days since epoch (valid 1970..2099, no leap-second care)
        let mut y = 1970i64;
        let mut rem = days;
        loop {
            let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
            let len = if leap { 366 } else { 365 };
            if rem < len { break; }
            rem -= len;
            y += 1;
        }
        let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
        let months = [31, if leap {29} else {28}, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        let mut m = 0usize;
        while rem >= months[m] { rem -= months[m]; m += 1; }
        format!("fifwc-{h}-{a}-{y:04}-{:02}-{:02}", m + 1, rem + 1)
    }).collect()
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
        let events: Vec<GammaEvent> = http.get(&url)
            .send().await.map_err(|e| BotError::Trading(format!("gamma: {e}")))?
            .json().await.map_err(|e| BotError::Trading(format!("gamma parse: {e}")))?;
        let Some(event) = events.into_iter().next() else { continue };

        let mut home_token = None;
        let mut draw_token = None;
        let mut away_token = None;
        for m in &event.markets {
            if m.closed { continue; }
            let yes = serde_json::from_str::<Vec<String>>(&m.clob_token_ids)
                .ok().and_then(|t| t.into_iter().next());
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
    let url = format!("{clob_url}/midpoint?token_id={token}");
    let resp: MidResponse = http.get(&url)
        .send().await.map_err(|e| BotError::Trading(format!("clob: {e}")))?
        .json().await.map_err(|e| BotError::Trading(format!("clob parse: {e}")))?;
    resp.mid.parse::<f64>().map_err(|e| BotError::Trading(format!("bad mid: {e}")))
}

/// Current venue midpoints for all three legs.
pub async fn fetch_prices(
    http: &reqwest::Client,
    clob_url: &str,
    market: &PolyMarketRef,
) -> Result<PolyPrices, BotError> {
    let (home, draw, away) = tokio::try_join!(
        fetch_mid(http, clob_url, &market.home_token),
        fetch_mid(http, clob_url, &market.draw_token),
        fetch_mid(http, clob_url, &market.away_token),
    )?;
    Ok(PolyPrices {
        home, draw, away,
        sampled_at_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default().as_millis() as u64,
    })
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
    fn test_fifa_codes_cover_current_txline_fixture_names() {
        for team in ["USA", "Bosnia & Herzegovina", "Cape Verde", "Ivory Coast",
                     "Congo DR", "Switzerland", "South Korea", "Czechia"] {
            assert!(fifa_code(team).is_some(), "missing FIFA code for {team}");
        }
    }
}
