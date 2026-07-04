use async_stream::stream;
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde::Deserialize;
use crate::{config::TxLineConfig, error::BotError, model::{MatchPhase, MatchState}};

// ── Raw API types (PascalCase — matches actual TxLINE wire format) ────────────

#[derive(Debug, Deserialize, Clone)]
pub struct RawOddsEvent {
    #[serde(rename = "FixtureId")]
    pub fixture_id: i64,
    #[serde(rename = "Ts")]
    pub ts: u64,
    #[serde(rename = "InRunning")]
    pub in_running: bool,
    /// Raw prices as integers × 1000 (e.g. 2358 = odds 2.358)
    #[serde(rename = "Prices")]
    pub prices: Vec<i64>,
    #[serde(rename = "PriceNames")]
    pub price_names: Vec<String>,
    #[serde(rename = "SuperOddsType")]
    pub market_type: String,
    /// Absent for some markets, and literal JSON `null` (not omitted) for
    /// most 1X2/O-U records in practice — must stay `Option`, not `String`,
    /// or serde rejects the whole event and every odds update is silently
    /// dropped (confirmed against real TxLINE production data).
    #[serde(rename = "MarketParameters", default)]
    pub market_params: Option<String>,
    /// `null` for the full-match market, `"half=1"` (or similar) for a
    /// period-specific market. TxLINE sends BOTH under the same
    /// `SuperOddsType: "1X2_PARTICIPANT_RESULT"` — treating them as one
    /// market makes the fair value swing wildly every time a period-scoped
    /// price (e.g. "who wins the first half") interleaves with the
    /// full-match price. Only `None` here is the market we price.
    #[serde(rename = "MarketPeriod", default)]
    pub market_period: Option<String>,
}

impl RawOddsEvent {
    /// True for the full-match 1X2 market — never a period-scoped one
    /// (half-time result, etc.) masquerading under the same `SuperOddsType`.
    pub fn is_full_match_1x2(&self) -> bool {
        self.market_type == "1X2_PARTICIPANT_RESULT" && self.market_period.is_none()
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct RawClock {
    #[serde(rename = "Seconds")]
    pub seconds: u32,
    #[serde(rename = "Running", default)]
    pub running: bool,
}

#[derive(Debug, Deserialize, Clone)]
pub struct RawScoreEvent {
    #[serde(rename = "FixtureId")]
    pub fixture_id: i64,
    #[serde(rename = "Ts")]
    pub ts: u64,
    #[serde(rename = "Action")]
    pub action: String,
    #[serde(rename = "Clock")]
    pub clock: Option<RawClock>,
    /// Numeric stat keys: "1" = home goals, "2" = away goals
    #[serde(rename = "Stats", default)]
    pub stats: std::collections::HashMap<String, serde_json::Value>,
    #[serde(rename = "StatusId")]
    pub status_id: Option<u8>,
    #[serde(rename = "Data", default)]
    pub data: serde_json::Value,
    /// Per-period score breakdown; only reliably present on
    /// `game_finalised`. `PE` holds penalty-shootout goals, which the
    /// cumulative `Stats` goal counters exclude.
    #[serde(rename = "Score", default)]
    pub score: serde_json::Value,
    #[serde(rename = "Participant1IsHome")]
    pub participant1_is_home: Option<bool>,
    /// Event sequence number — the key `/api/scores/stat-validation` uses
    /// to identify which update to prove on-chain.
    #[serde(rename = "Seq", default)]
    pub seq: u64,
}

// ── Domain types ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct OddsSnapshot {
    pub fixture_id: i64,
    pub home_odds: f64,
    pub draw_odds: f64,
    pub away_odds: f64,
    pub in_running: bool,
    pub timestamp_ms: u64,
}

impl OddsSnapshot {
    pub fn from_raw(raw: &RawOddsEvent) -> Result<Self, BotError> {
        // Only handle 1X2 market here; other types filtered by callers.
        // `Prices` is not guaranteed to be as long as `PriceNames` in real
        // TxLINE payloads (seen with an empty `Prices` array while
        // `PriceNames` still lists all three outcomes) — index via `.get`,
        // never `[i]`, or a malformed record panics the whole process.
        let idx = |name: &str| raw.price_names.iter().position(|n| n == name)
            .ok_or_else(|| BotError::Trading(format!("missing price '{name}'")));
        let price = |i: usize| raw.prices.get(i).copied()
            .map(|p| p as f64 / 1000.0)
            .ok_or_else(|| BotError::Trading(format!("price index {i} out of bounds")));

        Ok(Self {
            fixture_id: raw.fixture_id,
            home_odds: price(idx("part1")?)?,
            draw_odds: price(idx("draw")?)?,
            away_odds: price(idx("part2")?)?,
            in_running: raw.in_running,
            timestamp_ms: raw.ts,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ScoreAction {
    Goal,
    PenaltyOutcome { scored: bool },
    YellowCard,
    RedCard,
    Kickoff,
    Substitution,
    /// Final whistle of the whole tie — the result is official and the
    /// fixture's book can be settled.
    GameFinalised,
    Other(String),
}

#[derive(Debug, Clone)]
pub struct ScoreUpdate {
    pub fixture_id: i64,
    pub home_goals: u8,
    pub away_goals: u8,
    pub clock_seconds: u32,
    pub action: ScoreAction,
    pub match_state: MatchState,
    pub timestamp_ms: u64,
    /// (home, away) official goals from the Score.Total breakdown (incl.
    /// extra time, excl. shootout) — the display authority, since the
    /// Stats counters can retain a VAR-disallowed goal.
    pub official_goals: Option<(u8, u8)>,
    /// (home, away) goals after 90 minutes (Score H1+H2) — the settlement
    /// authority: 1X2 and O/U 2.5 are 90-minute markets.
    pub regulation_goals: Option<(u8, u8)>,
    /// TxLINE event sequence number, for on-chain stat validation.
    pub seq: u64,
}

impl ScoreUpdate {
    pub fn from_raw(raw: &RawScoreEvent) -> Self {
        let action = match raw.action.as_str() {
            "goal"            => ScoreAction::Goal,
            "penalty_outcome" => {
                let scored = raw.data["Outcome"].as_str() == Some("Scored");
                ScoreAction::PenaltyOutcome { scored }
            }
            "yellow_card"    => ScoreAction::YellowCard,
            "red_card"       => ScoreAction::RedCard,
            "kickoff"        => ScoreAction::Kickoff,
            "substitution"   => ScoreAction::Substitution,
            "game_finalised" => ScoreAction::GameFinalised,
            other            => ScoreAction::Other(other.to_string()),
        };

        let orient = |p1: Option<u8>, p2: Option<u8>| match (p1, p2) {
            (None, None) => None,
            (p1, p2) => {
                let (p1, p2) = (p1.unwrap_or(0), p2.unwrap_or(0));
                if raw.participant1_is_home.unwrap_or(true) {
                    Some((p1, p2))
                } else {
                    Some((p2, p1))
                }
            }
        };
        // The per-period Score breakdown's Total is the OFFICIAL result:
        // the cumulative Stats counters can retain a VAR-disallowed goal
        // (seen live: Portugal-Croatia finalised with Stats 2-2 but a
        // correct Score.Total of 2-1). Settlement must prefer this.
        let total_goals = |participant: &str| {
            raw.score[participant]["Total"]["Goals"].as_u64().map(|g| g as u8)
        };
        let official_goals = orient(total_goals("Participant1"), total_goals("Participant2"));

        // Regulation-only goals (H1+H2): 1X2 and O/U 2.5 are 90-minute
        // markets — extra-time goals do not count for settlement. A period
        // with no goals often omits the Goals key entirely, so a missing
        // key means 0 as long as the participant's Score object exists.
        let reg_goals = |participant: &str| {
            let p = &raw.score[participant];
            if p.is_null() { return None }
            let g = |half: &str| p[half]["Goals"].as_u64().unwrap_or(0) as u8;
            Some(g("H1") + g("H2"))
        };
        let regulation_goals = orient(reg_goals("Participant1"), reg_goals("Participant2"));

        let clock_seconds = raw.clock.as_ref().map_or(0, |c| c.seconds);
        let home_goals = raw.stats.get("1")
            .and_then(|v| v.as_u64()).unwrap_or(0) as u8;
        let away_goals = raw.stats.get("2")
            .and_then(|v| v.as_u64()).unwrap_or(0) as u8;
        let phase = raw.status_id
            .map(MatchPhase::from_status_id)
            .unwrap_or_default();

        Self {
            fixture_id: raw.fixture_id,
            home_goals,
            away_goals,
            clock_seconds,
            action,
            match_state: MatchState { home_goals, away_goals, clock_seconds, phase, regulation_goals: None },
            timestamp_ms: raw.ts,
            official_goals,
            regulation_goals,
            seq: raw.seq,
        }
    }
}

/// Fetches a Merkle proof for one stat of one score update — the input to
/// on-chain `validate_stat` (see `solana.rs`).
pub async fn fetch_stat_validation(
    http: &reqwest::Client,
    cfg: &crate::config::TxLineConfig,
    fixture_id: i64,
    seq: u64,
    stat_key: u32,
) -> Result<crate::solana::StatValidation, BotError> {
    let url = format!(
        "{}/api/scores/stat-validation?fixtureId={fixture_id}&seq={seq}&statKey={stat_key}",
        cfg.base_url
    );
    let resp = http.get(&url)
        .header("Authorization", format!("Bearer {}", cfg.jwt))
        .header("X-Api-Token", &cfg.api_token)
        .send().await.map_err(|e| BotError::Trading(format!("stat-validation: {e}")))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(BotError::Trading(format!("stat-validation HTTP {status}")));
    }
    resp.json().await.map_err(|e| BotError::Trading(format!("stat-validation parse: {e}")))
}

// ── Client ────────────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct TxLineClient {
    pub http: reqwest::Client,
    pub config: TxLineConfig,
}

impl TxLineClient {
    pub fn new(config: TxLineConfig) -> Self {
        Self { http: reqwest::Client::new(), config }
    }

    fn auth_headers(&self) -> [(&'static str, String); 2] {
        [
            ("Authorization", format!("Bearer {}", self.config.jwt)),
            ("X-Api-Token", self.config.api_token.clone()),
        ]
    }

    pub fn odds_stream(&self) -> impl futures_util::Stream<Item = Result<OddsSnapshot, BotError>> + '_ {
        let url = format!("{}/api/odds/stream", self.config.base_url);
        let headers = self.auth_headers();
        let http = self.http.clone();

        stream! {
            loop {
                let req = http.get(&url)
                    .header(headers[0].0, &headers[0].1)
                    .header(headers[1].0, &headers[1].1)
                    .header("Accept", "text/event-stream")
                    .header("Cache-Control", "no-cache");

                let resp = match req.send().await {
                    Ok(r) => r,
                    Err(e) => {
                        yield Err(BotError::Http(e));
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        continue;
                    }
                };

                let mut sse = resp.bytes_stream().eventsource();
                while let Some(event) = sse.next().await {
                    match event {
                        Ok(ev) if !ev.data.is_empty() && ev.data != ":" => {
                            if let Ok(raw) = serde_json::from_str::<RawOddsEvent>(&ev.data) {
                                if raw.is_full_match_1x2() {
                                    yield OddsSnapshot::from_raw(&raw);
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(e) => {
                            tracing::warn!("odds SSE error: {e}, reconnecting");
                            break;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }
    }

    pub fn scores_stream(&self) -> impl futures_util::Stream<Item = ScoreUpdate> + '_ {
        let url = format!("{}/api/scores/stream", self.config.base_url);
        let headers = self.auth_headers();
        let http = self.http.clone();

        stream! {
            loop {
                let req = http.get(&url)
                    .header(headers[0].0, &headers[0].1)
                    .header(headers[1].0, &headers[1].1)
                    .header("Accept", "text/event-stream")
                    .header("Cache-Control", "no-cache");

                let resp = match req.send().await {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::warn!("scores connect error: {e}, retrying");
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        continue;
                    }
                };

                let mut sse = resp.bytes_stream().eventsource();
                while let Some(event) = sse.next().await {
                    match event {
                        Ok(ev) if !ev.data.is_empty() && ev.data != ":" => {
                            if let Ok(raw) = serde_json::from_str::<RawScoreEvent>(&ev.data) {
                                yield ScoreUpdate::from_raw(&raw);
                            }
                        }
                        Ok(_) => {}
                        Err(e) => {
                            tracing::warn!("scores SSE error: {e}, reconnecting");
                            break;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_real_odds_format() {
        // Actual format from TxLINE SSE stream
        let json = r#"{
            "FixtureId": 18172469,
            "Ts": 1782758000000,
            "InRunning": true,
            "Prices": [2563, 1987, 9378],
            "PriceNames": ["part1", "draw", "part2"],
            "SuperOddsType": "1X2_PARTICIPANT_RESULT",
            "MarketParameters": ""
        }"#;
        let raw: RawOddsEvent = serde_json::from_str(json).unwrap();
        let snap = OddsSnapshot::from_raw(&raw).unwrap();
        assert_eq!(snap.fixture_id, 18172469);
        assert!((snap.home_odds - 2.563).abs() < 1e-9);
        assert!((snap.draw_odds - 1.987).abs() < 1e-9);
        assert!((snap.away_odds - 9.378).abs() < 1e-9);
        assert!(snap.in_running);
    }

    #[test]
    fn test_parse_odds_with_null_market_parameters() {
        // Real production payload — MarketParameters is literal JSON null
        // (not omitted, not ""), which a plain `String` field rejects
        // outright, silently dropping every such odds update.
        let json = r#"{
            "FixtureId": 18172280,
            "MessageId": "1835615071:00003:000039-10021-stab",
            "Ts": 1782757820153,
            "Bookmaker": "TXLineStablePriceDemargined",
            "BookmakerId": 10021,
            "SuperOddsType": "1X2_PARTICIPANT_RESULT",
            "GameState": null,
            "InRunning": false,
            "MarketParameters": null,
            "MarketPeriod": null,
            "PriceNames": ["part1", "draw", "part2"],
            "Prices": [2419, 3260, 3572],
            "Pct": ["41.339", "30.675", "27.996"]
        }"#;
        let raw: RawOddsEvent = serde_json::from_str(json).unwrap();
        let snap = OddsSnapshot::from_raw(&raw).unwrap();
        assert_eq!(snap.fixture_id, 18172280);
        assert!((snap.home_odds - 2.419).abs() < 1e-9);
        assert_eq!(raw.market_params, None);
    }

    #[test]
    fn test_parse_odds_with_empty_prices_does_not_panic() {
        // Real production payload — PriceNames lists all three outcomes but
        // Prices is empty (market suspended / no current quote). Indexing
        // `raw.prices[i]` unchecked panics the whole process on this; must
        // return an error instead.
        let json = r#"{
            "FixtureId": 1,
            "Ts": 1000,
            "InRunning": false,
            "Prices": [],
            "PriceNames": ["part1", "draw", "part2"],
            "SuperOddsType": "1X2_PARTICIPANT_RESULT",
            "MarketParameters": null
        }"#;
        let raw: RawOddsEvent = serde_json::from_str(json).unwrap();
        assert!(OddsSnapshot::from_raw(&raw).is_err());
    }

    #[test]
    fn test_period_scoped_1x2_is_not_full_match() {
        // Real production data (England vs Congo DR): TxLINE sends BOTH the
        // full-match 1X2 market (MarketPeriod: null) and the first-half-only
        // 1X2 market (MarketPeriod: "half=1") under the identical
        // SuperOddsType "1X2_PARTICIPANT_RESULT". Treating both as the same
        // market made fair value swing wildly (away implied ~22% on the
        // full-match line vs ~55% on the first-half line) every time the two
        // interleaved. Only the full-match (null period) line may be priced.
        let full_match = r#"{
            "FixtureId": 18179764, "Ts": 1782922879674, "InRunning": true,
            "Prices": [2066, 3359, 4581], "PriceNames": ["part1", "draw", "part2"],
            "SuperOddsType": "1X2_PARTICIPANT_RESULT",
            "MarketParameters": null, "MarketPeriod": null
        }"#;
        let first_half = r#"{
            "FixtureId": 18179764, "Ts": 1782922879604, "InRunning": true,
            "Prices": [7703, 3144, 1811], "PriceNames": ["part1", "draw", "part2"],
            "SuperOddsType": "1X2_PARTICIPANT_RESULT",
            "MarketParameters": null, "MarketPeriod": "half=1"
        }"#;

        let full_match_raw: RawOddsEvent = serde_json::from_str(full_match).unwrap();
        let first_half_raw: RawOddsEvent = serde_json::from_str(first_half).unwrap();

        assert!(full_match_raw.is_full_match_1x2(), "null MarketPeriod must be accepted");
        assert!(!first_half_raw.is_full_match_1x2(), "half=1 MarketPeriod must be rejected");
    }

    #[test]
    fn test_parse_real_scores_format() {
        // Actual format from TxLINE SSE stream (Netherlands vs Morocco)
        let json = r#"{
            "FixtureId": 18172280,
            "Ts": 1782758001000,
            "Action": "goal",
            "Clock": { "Seconds": 4287, "Running": true },
            "Stats": { "1": 1, "2": 0, "3": 2 },
            "StatusId": 4,
            "Data": {}
        }"#;
        let raw: RawScoreEvent = serde_json::from_str(json).unwrap();
        let update = ScoreUpdate::from_raw(&raw);
        assert_eq!(update.fixture_id, 18172280);
        assert_eq!(update.home_goals, 1);
        assert_eq!(update.away_goals, 0);
        assert_eq!(update.clock_seconds, 4287);
        assert!(matches!(update.action, ScoreAction::Goal));
        assert_eq!(update.match_state.phase, MatchPhase::Regular);
    }

    #[test]
    fn test_parse_penalty_outcome() {
        let json = r#"{
            "FixtureId": 18172280,
            "Ts": 1782800000000,
            "Action": "penalty_outcome",
            "Clock": { "Seconds": 0, "Running": false },
            "Stats": { "1": 1, "2": 1 },
            "StatusId": 12,
            "Data": { "Outcome": "Scored", "PlayerId": 442736 }
        }"#;
        let raw: RawScoreEvent = serde_json::from_str(json).unwrap();
        let update = ScoreUpdate::from_raw(&raw);
        assert!(matches!(update.action, ScoreAction::PenaltyOutcome { scored: true }));
        assert_eq!(update.match_state.phase, MatchPhase::Penalties);
    }

    #[test]
    fn test_extra_time_phase_from_status_id() {
        let json = r#"{
            "FixtureId": 18172280,
            "Ts": 1782790000000,
            "Action": "safe_possession",
            "Clock": { "Seconds": 6900, "Running": true },
            "Stats": { "1": 1, "2": 1 },
            "StatusId": 9,
            "Data": {}
        }"#;
        let raw: RawScoreEvent = serde_json::from_str(json).unwrap();
        let update = ScoreUpdate::from_raw(&raw);
        assert_eq!(update.match_state.phase, MatchPhase::ExtraTime);
        assert_eq!(update.clock_seconds, 6900);
        assert_eq!(update.match_state.minute(), 115);
    }
}
