//! Read-only HTTP API over the live engine state — quotes, match state, and
//! positions. Exists so a judge (or a future dashboard) can inspect what the
//! bot is doing without tailing logs. Domain types (`Engine`, `MarketQuote`,
//! `FixtureBook`, ...) stay serde-free; this module owns the wire format,
//! mirroring how `txline.rs` keeps `Raw*` wire structs separate from domain
//! types.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::get,
    Json, Router,
};
use serde::Serialize;
use tower_http::services::ServeDir;

use crate::engine::Engine;
use crate::position::{FixtureBook, LegBook};
use crate::quoting::{LegQuote, MarketQuote};

/// The React dashboard build (`dashboard/` → `npm run build`) lands here.
/// Anchored to the crate manifest dir so it resolves regardless of the
/// working directory the binary is launched from.
const STATIC_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/static");

/// A fixture with no new event in this long is treated as stale in the
/// dashboard — most likely its match ended and the recording stopped
/// growing, since the engine gets no explicit "match over" signal.
const STALE_THRESHOLD_SECS: u64 = 180;

/// Fixture labels resolve over time — new knockout fixtures enter the TxLINE
/// snapshot days after they first appear in the odds feed — so the map is
/// shared behind a lock and refreshed periodically by the running mode.
pub type SharedLabels = Arc<RwLock<HashMap<i64, String>>>;

#[derive(Clone)]
pub struct AppState {
    pub engine: Arc<RwLock<Engine>>,
    pub labels: SharedLabels,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/fixtures", get(list_fixtures))
        .route("/fixtures/:id", get(fixture_detail))
        .route("/positions", get(positions))
        .route("/dashboard-data", get(dashboard_data))
        .with_state(state)
        .fallback_service(ServeDir::new(STATIC_DIR))
}

fn label_for(labels: &SharedLabels, fixture_id: i64) -> String {
    labels.read().unwrap().get(&fixture_id).cloned()
        .unwrap_or_else(|| format!("fixture_{fixture_id}"))
}

// ── GET /health ──────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct HealthDto {
    status: &'static str,
}

async fn health() -> Json<HealthDto> {
    Json(HealthDto { status: "ok" })
}

// ── GET /fixtures ────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct FixtureSummaryDto {
    fixture_id: i64,
    label: String,
    minute: u32,
    home_goals: u8,
    away_goals: u8,
    phase: String,
    quoting: bool,
}

async fn list_fixtures(State(state): State<AppState>) -> Json<Vec<FixtureSummaryDto>> {
    let engine = state.engine.read().unwrap();
    let mut ids: Vec<i64> = engine.fixture_ids().copied().collect();
    ids.sort();

    let out = ids.into_iter().filter_map(|fid| {
        let match_state = engine.match_state(fid)?;
        let quoting = engine.quote(fid).map(|q| !q.skip).unwrap_or(false);
        Some(FixtureSummaryDto {
            fixture_id: fid,
            label: label_for(&state.labels, fid),
            minute: match_state.minute(),
            home_goals: match_state.home_goals,
            away_goals: match_state.away_goals,
            phase: format!("{:?}", match_state.phase),
            quoting,
        })
    }).collect();

    Json(out)
}

// ── GET /fixtures/:id ────────────────────────────────────────────────────────

#[derive(Serialize)]
struct LegQuoteDto {
    fair_prob: f64,
    bid_prob: f64,
    ask_prob: f64,
    bid_odds: f64,
    ask_odds: f64,
}

impl From<&LegQuote> for LegQuoteDto {
    fn from(q: &LegQuote) -> Self {
        Self {
            fair_prob: q.fair_prob,
            bid_prob: q.bid_prob,
            ask_prob: q.ask_prob,
            bid_odds: q.bid_odds,
            ask_odds: q.ask_odds,
        }
    }
}

#[derive(Serialize)]
struct QuoteDto {
    home: LegQuoteDto,
    draw: LegQuoteDto,
    away: LegQuoteDto,
    over_25: LegQuoteDto,
    under_25: LegQuoteDto,
    half_spread: f64,
    skip: bool,
}

impl From<&MarketQuote> for QuoteDto {
    fn from(q: &MarketQuote) -> Self {
        Self {
            home: (&q.home).into(),
            draw: (&q.draw).into(),
            away: (&q.away).into(),
            over_25: (&q.over_25).into(),
            under_25: (&q.under_25).into(),
            half_spread: q.half_spread,
            skip: q.skip,
        }
    }
}

#[derive(Serialize)]
struct FixtureDetailDto {
    fixture_id: i64,
    label: String,
    minute: u32,
    home_goals: u8,
    away_goals: u8,
    phase: String,
    quote: Option<QuoteDto>,
    max_loss_usdc: f64,
    realized_pnl_usdc: f64,
}

async fn fixture_detail(
    State(state): State<AppState>,
    Path(fixture_id): Path<i64>,
) -> Result<Json<FixtureDetailDto>, StatusCode> {
    let engine = state.engine.read().unwrap();
    let match_state = engine.match_state(fixture_id).ok_or(StatusCode::NOT_FOUND)?;

    let (max_loss_usdc, realized_pnl_usdc) = match engine.book(fixture_id) {
        Some(book) => (
            book.max_loss(),
            book.home.realized_pnl + book.draw.realized_pnl + book.away.realized_pnl
                + book.over25.realized_pnl + book.under25.realized_pnl,
        ),
        None => (0.0, 0.0),
    };

    Ok(Json(FixtureDetailDto {
        fixture_id,
        label: label_for(&state.labels, fixture_id),
        minute: match_state.minute(),
        home_goals: match_state.home_goals,
        away_goals: match_state.away_goals,
        phase: format!("{:?}", match_state.phase),
        quote: engine.quote(fixture_id).map(QuoteDto::from),
        max_loss_usdc,
        realized_pnl_usdc,
    }))
}

// ── GET /positions ───────────────────────────────────────────────────────────

#[derive(Serialize)]
struct FixtureExposureDto {
    fixture_id: i64,
    label: String,
    net_home: f64,
    net_draw: f64,
    net_away: f64,
    net_over25: f64,
    net_under25: f64,
    max_loss_usdc: f64,
    /// Mark-to-market P&L at the current fair value — *not* the same as
    /// realized P&L, which stays 0 until a match is settled (not yet wired
    /// up: nothing currently detects "this match has ended").
    unrealized_pnl_usdc: f64,
}

#[derive(Serialize)]
struct PositionsDto {
    capital_usdc: f64,
    realized_pnl_usdc: f64,
    unrealized_pnl_usdc: f64,
    exposure_pct: f64,
    fixtures: Vec<FixtureExposureDto>,
}

async fn positions(State(state): State<AppState>) -> Json<PositionsDto> {
    let engine = state.engine.read().unwrap();
    let pm = engine.positions();

    let fixtures: Vec<FixtureExposureDto> = engine.position_fixture_ids().copied().filter_map(|fid| {
        let book = engine.book(fid)?;
        let unrealized_pnl_usdc = engine.fair_value(fid).map(|fv| book.unrealized_pnl(fv)).unwrap_or(0.0);
        Some(FixtureExposureDto {
            fixture_id: fid,
            label: label_for(&state.labels, fid),
            net_home: book.home.net_stake,
            net_draw: book.draw.net_stake,
            net_away: book.away.net_stake,
            net_over25: book.over25.net_stake,
            net_under25: book.under25.net_stake,
            max_loss_usdc: book.max_loss(),
            unrealized_pnl_usdc,
        })
    }).collect();

    Json(PositionsDto {
        capital_usdc: pm.capital_usdc,
        realized_pnl_usdc: pm.realized_pnl,
        unrealized_pnl_usdc: fixtures.iter().map(|f| f.unrealized_pnl_usdc).sum(),
        exposure_pct: pm.exposure_pct(),
        fixtures,
    })
}

// ── GET /dashboard-data ──────────────────────────────────────────────────────
// One aggregate payload for the web dashboard — avoids an N+1 request pattern
// where the frontend would otherwise call `/fixtures` then `/fixtures/:id`
// per match on every poll.

#[derive(Serialize)]
struct DashboardFixtureDto {
    fixture_id: i64,
    label: String,
    minute: u32,
    home_goals: u8,
    away_goals: u8,
    phase: String,
    /// TxLINE's own live/pre-match flag — lets the frontend explain *why*
    /// a fixture isn't quoting (pre-match vs penalties vs no odds yet).
    in_running: bool,
    /// No new event for `STALE_THRESHOLD_SECS` — most likely the match
    /// ended and its recording stopped growing.
    stale: bool,
    /// TxLINE sent `game_finalised` — result official, book settled.
    finished: bool,
    /// On-chain audit of the settled score against the Merkle root TxODDS
    /// anchors on Solana. `None` until the fixture finishes.
    verification: Option<VerificationDto>,
    quote: Option<QuoteDto>,
    max_loss_usdc: f64,
    /// Mark-to-market P&L at the current fair value.
    unrealized_pnl_usdc: f64,
    /// Actual trade activity for this fixture — the quote table alone shows
    /// what we're *willing* to trade at, not what's actually been filled.
    position: Option<FixturePositionDto>,
}

#[derive(Serialize)]
struct VerificationDto {
    /// "pending" | "verified" | "failed"
    status: &'static str,
    /// Solana slot the proof was checked at (verified only).
    slot: Option<u64>,
    reason: Option<String>,
}

impl From<&crate::engine::VerificationStatus> for VerificationDto {
    fn from(v: &crate::engine::VerificationStatus) -> Self {
        use crate::engine::VerificationStatus::*;
        match v {
            Pending => Self { status: "pending", slot: None, reason: None },
            Verified { slot } => Self { status: "verified", slot: Some(*slot), reason: None },
            Failed { reason } => Self { status: "failed", slot: None, reason: Some(reason.clone()) },
        }
    }
}

#[derive(Serialize)]
struct PositionLegDto {
    fill_count: u32,
    /// Positive = net long (we back this outcome), negative = net short.
    net_stake: f64,
    avg_prob: f64,
}

impl From<&LegBook> for PositionLegDto {
    fn from(b: &LegBook) -> Self {
        Self { fill_count: b.fill_count, net_stake: b.net_stake, avg_prob: b.avg_prob }
    }
}

#[derive(Serialize)]
struct FixturePositionDto {
    total_fills: u32,
    home: PositionLegDto,
    draw: PositionLegDto,
    away: PositionLegDto,
    over_25: PositionLegDto,
    under_25: PositionLegDto,
}

impl From<&FixtureBook> for FixturePositionDto {
    fn from(b: &FixtureBook) -> Self {
        Self {
            total_fills: b.home.fill_count + b.draw.fill_count + b.away.fill_count
                + b.over25.fill_count + b.under25.fill_count,
            home: (&b.home).into(),
            draw: (&b.draw).into(),
            away: (&b.away).into(),
            over_25: (&b.over25).into(),
            under_25: (&b.under25).into(),
        }
    }
}

#[derive(Serialize)]
struct SettledMatchDto {
    fixture_id: i64,
    label: String,
    home_goals: u8,
    away_goals: u8,
    /// Winning 1X2 leg: "Home" | "Draw" | "Away".
    result: String,
    trades: u32,
    realized_pnl_usdc: f64,
    capital_after_usdc: f64,
    timestamp_ms: u64,
}

#[derive(Serialize)]
struct DashboardDto {
    fixtures: Vec<DashboardFixtureDto>,
    capital_usdc: f64,
    /// The equity curve's origin.
    capital_start_usdc: f64,
    realized_pnl_usdc: f64,
    unrealized_pnl_usdc: f64,
    exposure_pct: f64,
    /// Settled matches in settlement order — capital_after over these is
    /// the portfolio's equity curve.
    history: Vec<SettledMatchDto>,
}

async fn dashboard_data(State(state): State<AppState>) -> Json<DashboardDto> {
    let engine = state.engine.read().unwrap();
    let pm = engine.positions();

    let mut ids: Vec<i64> = engine.fixture_ids().copied().collect();
    ids.sort();

    let fixtures: Vec<DashboardFixtureDto> = ids.into_iter().filter_map(|fid| {
        let match_state = engine.match_state(fid)?;
        let book = engine.book(fid);
        let unrealized_pnl_usdc = book.zip(engine.fair_value(fid))
            .map(|(b, fv)| b.unrealized_pnl(fv)).unwrap_or(0.0);
        Some(DashboardFixtureDto {
            fixture_id: fid,
            label: label_for(&state.labels, fid),
            minute: match_state.minute(),
            home_goals: match_state.home_goals,
            away_goals: match_state.away_goals,
            phase: format!("{:?}", match_state.phase),
            in_running: engine.is_in_running(fid),
            stale: engine.seconds_since_last_update(fid).unwrap_or(0) > STALE_THRESHOLD_SECS,
            finished: engine.is_finished(fid),
            verification: engine.verification(fid).map(VerificationDto::from),
            quote: engine.quote(fid).map(QuoteDto::from),
            max_loss_usdc: book.map(|b| b.max_loss()).unwrap_or(0.0),
            unrealized_pnl_usdc,
            position: book.map(FixturePositionDto::from),
        })
    }).collect();

    let history = engine.settlement_history().iter().map(|s| SettledMatchDto {
        fixture_id: s.fixture_id,
        label: label_for(&state.labels, s.fixture_id),
        home_goals: s.home_goals,
        away_goals: s.away_goals,
        result: format!("{:?}", s.result),
        trades: s.trades,
        realized_pnl_usdc: s.realized_pnl,
        capital_after_usdc: s.capital_after,
        timestamp_ms: s.timestamp_ms,
    }).collect();

    Json(DashboardDto {
        unrealized_pnl_usdc: fixtures.iter().map(|f| f.unrealized_pnl_usdc).sum(),
        fixtures,
        capital_usdc: pm.capital_usdc,
        capital_start_usdc: engine.starting_capital(),
        realized_pnl_usdc: pm.realized_pnl,
        exposure_pct: pm.exposure_pct(),
        history,
    })
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use crate::config::{QuotingConfig, RiskConfig};
    use crate::position::{Direction, Fill, Leg};
    use crate::txline::OddsSnapshot;

    fn test_quoting_cfg() -> QuotingConfig {
        QuotingConfig {
            base_spread: 0.04,
            post_goal_mult: 3.0,
            endgame_mult: 1.5,
            quote_refresh_secs: 5,
            offer_expiry_secs: 30,
            divergence_threshold: 0.05,
            divergence_mult: 2.0,
        }
    }

    fn test_risk_cfg() -> RiskConfig {
        RiskConfig {
            capital_usdc: 1000.0,
            max_exposure_pct: 0.10,
            yellow_threshold_pct: 0.70,
            red_threshold_pct: 0.90,
            circuit_breaker_pct: 0.20,
        }
    }

    fn state_with_engine(engine: Engine) -> AppState {
        AppState {
            engine: Arc::new(RwLock::new(engine)),
            labels: Arc::new(RwLock::new(HashMap::from([(1i64, "Team_A_vs_Team_B".to_string())]))),
        }
    }

    async fn body_json(response: axum::response::Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn test_health_returns_ok() {
        let state = state_with_engine(Engine::new(test_quoting_cfg(), test_risk_cfg()));
        let app = router(state);

        let resp = app.oneshot(Request::builder().uri("/health").body(Body::empty()).unwrap())
            .await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_json(resp).await["status"], "ok");
    }

    #[tokio::test]
    async fn test_list_fixtures_includes_seen_fixture() {
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.on_odds(&OddsSnapshot {
            fixture_id: 1, home_odds: 1.80, draw_odds: 3.20, away_odds: 8.00,
            in_running: true, timestamp_ms: 1000,
        });
        let app = router(state_with_engine(engine));

        let resp = app.oneshot(Request::builder().uri("/fixtures").body(Body::empty()).unwrap())
            .await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let json = body_json(resp).await;
        assert_eq!(json[0]["fixture_id"], 1);
        assert_eq!(json[0]["label"], "Team_A_vs_Team_B");
        assert_eq!(json[0]["quoting"], true);
    }

    #[tokio::test]
    async fn test_fixture_detail_404_for_unknown_fixture() {
        let state = state_with_engine(Engine::new(test_quoting_cfg(), test_risk_cfg()));
        let app = router(state);

        let resp = app.oneshot(Request::builder().uri("/fixtures/999").body(Body::empty()).unwrap())
            .await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_dashboard_data_aggregates_fixtures_and_portfolio() {
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.on_odds(&OddsSnapshot {
            fixture_id: 1, home_odds: 1.80, draw_odds: 3.20, away_odds: 8.00,
            in_running: true, timestamp_ms: 1000,
        });
        engine.apply_fill(&Fill {
            fixture_id: 1, leg: Leg::Home, direction: Direction::Long,
            probability: 0.5, stake: 100.0, timestamp_ms: 1000,
        });
        let app = router(state_with_engine(engine));

        let resp = app.oneshot(Request::builder().uri("/dashboard-data").body(Body::empty()).unwrap())
            .await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let json = body_json(resp).await;
        assert_eq!(json["fixtures"][0]["fixture_id"], 1);
        assert_eq!(json["fixtures"][0]["label"], "Team_A_vs_Team_B");
        assert_eq!(json["fixtures"][0]["in_running"], true);
        assert_eq!(json["fixtures"][0]["stale"], false, "freshly-created fixture must not be stale");
        assert!(json["fixtures"][0]["quote"]["home"]["fair_prob"].as_f64().is_some());
        assert!((json["fixtures"][0]["max_loss_usdc"].as_f64().unwrap() - 100.0).abs() < 1e-9);
        assert!((json["exposure_pct"].as_f64().unwrap() - 0.10).abs() < 1e-9);

        // Bought Home at avg_prob=0.5 (stake 100) — mark-to-market against
        // whatever the Poisson model's current fair_prob for Home actually
        // is, cross-checked against the leg's own reported fair value
        // rather than hardcoding a number that depends on model internals.
        let fair_home = json["fixtures"][0]["quote"]["home"]["fair_prob"].as_f64().unwrap();
        let expected_upnl = 100.0 * (fair_home / 0.5 - 1.0);
        let upnl = json["fixtures"][0]["unrealized_pnl_usdc"].as_f64().unwrap();
        assert!((upnl - expected_upnl).abs() < 1e-6, "upnl={upnl} expected={expected_upnl}");
        assert!((json["unrealized_pnl_usdc"].as_f64().unwrap() - expected_upnl).abs() < 1e-6,
            "portfolio total should equal the single fixture's unrealized P&L");

        let pos = &json["fixtures"][0]["position"];
        assert_eq!(pos["total_fills"], 1);
        assert_eq!(pos["home"]["fill_count"], 1);
        assert!((pos["home"]["net_stake"].as_f64().unwrap() - 100.0).abs() < 1e-9);
        assert!((pos["home"]["avg_prob"].as_f64().unwrap() - 0.5).abs() < 1e-9);
        assert_eq!(pos["draw"]["fill_count"], 0, "untraded legs still report zero, not absent");
    }

    #[tokio::test]
    async fn test_positions_reflects_applied_fill() {
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.apply_fill(&Fill {
            fixture_id: 1, leg: Leg::Home, direction: Direction::Long,
            probability: 0.5, stake: 100.0, timestamp_ms: 1000,
        });
        let app = router(state_with_engine(engine));

        let resp = app.oneshot(Request::builder().uri("/positions").body(Body::empty()).unwrap())
            .await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let json = body_json(resp).await;
        assert!((json["exposure_pct"].as_f64().unwrap() - 0.10).abs() < 1e-9);
        assert_eq!(json["fixtures"][0]["fixture_id"], 1);
        assert!((json["fixtures"][0]["net_home"].as_f64().unwrap() - 100.0).abs() < 1e-9);
        // No odds ever seen for this fixture (only a raw apply_fill), so
        // there's no fair value to mark against — must fall back to 0, not
        // panic or omit the field.
        assert_eq!(json["fixtures"][0]["unrealized_pnl_usdc"].as_f64().unwrap(), 0.0);
        assert_eq!(json["unrealized_pnl_usdc"].as_f64().unwrap(), 0.0);
    }
}
