use async_stream::stream;
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde::Deserialize;
use crate::{config::TxLineConfig, error::BotError};

// ── Raw API types ────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, Clone)]
pub struct RawOddsEvent {
    #[serde(rename = "fixtureId")]
    pub fixture_id: String,
    pub ts: u64,
    #[serde(rename = "inRunning")]
    pub in_running: bool,
    pub prices: Vec<f64>,
    #[serde(rename = "priceNames")]
    pub price_names: Vec<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct RawScoreStats {
    pub score_home: Option<u8>,
    pub score_away: Option<u8>,
    pub minute: Option<u8>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct RawScoreEvent {
    #[serde(rename = "fixtureId")]
    pub fixture_id: String,
    pub timestamp: u64,
    pub action: String,
    pub stats: RawScoreStats,
}

// ── Domain types ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct OddsSnapshot {
    pub fixture_id: String,
    pub home_odds: f64,
    pub draw_odds: f64,
    pub away_odds: f64,
    pub in_running: bool,
    pub timestamp: u64,
}

impl OddsSnapshot {
    pub fn from_raw(raw: &RawOddsEvent) -> Result<Self, BotError> {
        let idx_1 = raw.price_names.iter().position(|n| n == "1")
            .ok_or_else(|| BotError::Trading("missing price '1'".into()))?;
        let idx_x = raw.price_names.iter().position(|n| n == "X")
            .ok_or_else(|| BotError::Trading("missing price 'X'".into()))?;
        let idx_2 = raw.price_names.iter().position(|n| n == "2")
            .ok_or_else(|| BotError::Trading("missing price '2'".into()))?;
        Ok(Self {
            fixture_id: raw.fixture_id.clone(),
            home_odds: raw.prices[idx_1],
            draw_odds: raw.prices[idx_x],
            away_odds: raw.prices[idx_2],
            in_running: raw.in_running,
            timestamp: raw.ts,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ScoreAction {
    Goal,
    YellowCard,
    RedCard,
    Kickoff,
    Fulltime,
    Other(String),
}

#[derive(Debug, Clone)]
pub struct ScoreUpdate {
    pub fixture_id: String,
    pub home_goals: u8,
    pub away_goals: u8,
    pub minute: u8,
    pub action: ScoreAction,
    pub timestamp: u64,
}

impl ScoreUpdate {
    pub fn from_raw(raw: &RawScoreEvent) -> Result<Self, BotError> {
        let action = match raw.action.as_str() {
            "goal"        => ScoreAction::Goal,
            "yellow_card" => ScoreAction::YellowCard,
            "red_card"    => ScoreAction::RedCard,
            "kickoff"     => ScoreAction::Kickoff,
            "fulltime"    => ScoreAction::Fulltime,
            other         => ScoreAction::Other(other.to_string()),
        };
        Ok(Self {
            fixture_id: raw.fixture_id.clone(),
            home_goals: raw.stats.score_home.unwrap_or(0),
            away_goals: raw.stats.score_away.unwrap_or(0),
            minute: raw.stats.minute.unwrap_or(0),
            action,
            timestamp: raw.timestamp,
        })
    }
}

// ── Client ───────────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct TxLineClient {
    pub http: reqwest::Client,
    pub config: TxLineConfig,
}

impl TxLineClient {
    pub fn new(config: TxLineConfig) -> Self {
        Self { http: reqwest::Client::new(), config }
    }

    pub async fn fetch_odds_snapshot(&self, fixture_id: &str) -> Result<OddsSnapshot, BotError> {
        let url = format!("{}/api/odds/snapshot/{}", self.config.base_url, fixture_id);
        let resp: Vec<RawOddsEvent> = self.http
            .get(&url)
            .header("Authorization", format!("Bearer {}", self.config.jwt))
            .header("X-Api-Token", &self.config.api_token)
            .send().await?
            .json().await?;
        let raw = resp.into_iter().next()
            .ok_or_else(|| BotError::Trading("empty snapshot response".into()))?;
        OddsSnapshot::from_raw(&raw)
    }

    pub async fn fetch_historical_scores(&self, fixture_id: &str) -> Result<Vec<ScoreUpdate>, BotError> {
        let url = format!("{}/api/scores/historical/{}", self.config.base_url, fixture_id);
        let resp: Vec<RawScoreEvent> = self.http
            .get(&url)
            .header("Authorization", format!("Bearer {}", self.config.jwt))
            .header("X-Api-Token", &self.config.api_token)
            .send().await?
            .json().await?;
        resp.iter().map(ScoreUpdate::from_raw).collect()
    }
}

impl TxLineClient {
    pub fn odds_stream(&self) -> impl futures_util::Stream<Item = Result<OddsSnapshot, BotError>> + '_ {
        let url = format!("{}/api/odds/stream", self.config.base_url);
        let token = self.config.api_token.clone();
        let jwt = self.config.jwt.clone();
        let http = self.http.clone();

        stream! {
            loop {
                let resp = match http.get(&url)
                    .header("Authorization", format!("Bearer {jwt}"))
                    .header("X-Api-Token", &token)
                    .header("Accept", "text/event-stream")
                    .header("Cache-Control", "no-cache")
                    .send().await
                {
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
                        Ok(ev) if ev.event == "message" || ev.event.is_empty() => {
                            match serde_json::from_str::<RawOddsEvent>(&ev.data) {
                                Ok(raw) => yield OddsSnapshot::from_raw(&raw),
                                Err(_) => {} // skip heartbeats / unparseable
                            }
                        }
                        Ok(_) => {}
                        Err(e) => {
                            tracing::warn!("odds SSE error: {e}, reconnecting in 2s");
                            break;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }
    }

    pub fn scores_stream(&self) -> impl futures_util::Stream<Item = Result<ScoreUpdate, BotError>> + '_ {
        let url = format!("{}/api/scores/stream", self.config.base_url);
        let token = self.config.api_token.clone();
        let jwt = self.config.jwt.clone();
        let http = self.http.clone();

        stream! {
            loop {
                let resp = match http.get(&url)
                    .header("Authorization", format!("Bearer {jwt}"))
                    .header("X-Api-Token", &token)
                    .header("Accept", "text/event-stream")
                    .header("Cache-Control", "no-cache")
                    .send().await
                {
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
                        Ok(ev) if ev.event == "message" || ev.event.is_empty() => {
                            match serde_json::from_str::<RawScoreEvent>(&ev.data) {
                                Ok(raw) => yield ScoreUpdate::from_raw(&raw),
                                Err(_) => {}
                            }
                        }
                        Ok(_) => {}
                        Err(e) => {
                            tracing::warn!("scores SSE error: {e}, reconnecting in 2s");
                            break;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_odds_snapshot() {
        let json = r#"[{
            "fixtureId": "wc2026_bra_ger",
            "ts": 1750000000,
            "inRunning": true,
            "prices": [1.65, 3.50, 5.00],
            "priceNames": ["1", "X", "2"]
        }]"#;
        let events: Vec<RawOddsEvent> = serde_json::from_str(json).unwrap();
        let snap = OddsSnapshot::from_raw(&events[0]).unwrap();
        assert_eq!(snap.fixture_id, "wc2026_bra_ger");
        assert!((snap.home_odds - 1.65).abs() < 1e-9);
        assert!((snap.draw_odds - 3.50).abs() < 1e-9);
        assert!((snap.away_odds - 5.00).abs() < 1e-9);
        assert!(snap.in_running);
    }

    #[test]
    fn test_parse_score_update_goal() {
        let json = r#"{
            "fixtureId": "wc2026_bra_ger",
            "timestamp": 1750001234,
            "action": "goal",
            "stats": { "score_home": 1, "score_away": 0, "minute": 35 }
        }"#;
        let raw: RawScoreEvent = serde_json::from_str(json).unwrap();
        let update = ScoreUpdate::from_raw(&raw).unwrap();
        assert_eq!(update.home_goals, 1);
        assert_eq!(update.away_goals, 0);
        assert_eq!(update.minute, 35);
        assert!(matches!(update.action, ScoreAction::Goal));
    }

    #[test]
    fn test_parse_sse_odds_line() {
        let line = r#"{"fixtureId":"wc_bra_ger","ts":1750000001,"inRunning":true,"prices":[1.70,3.40,4.80],"priceNames":["1","X","2"]}"#;
        let raw: RawOddsEvent = serde_json::from_str(line).unwrap();
        let snap = OddsSnapshot::from_raw(&raw).unwrap();
        assert!((snap.home_odds - 1.70).abs() < 1e-9);
    }
}
