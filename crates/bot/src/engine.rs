//! Wires TxLINE market data into fair-value pricing, quoting, and position
//! tracking for every fixture the bot has seen. Pricing itself is pure and
//! deterministic: all timing that affects quotes (danger-meter windows,
//! post-goal blackout) is driven by event timestamps from TxLINE, never the
//! wall clock — so replaying a recorded match reproduces the exact same
//! quotes as the live run did. The one deliberate exception is staleness
//! tracking (`seconds_since_last_update`), which is inherently an
//! operational "have we heard anything recently" question and uses real
//! wall-clock time on purpose.

use std::collections::HashMap;
use std::time::Instant;

use crate::config::{QuotingConfig, RiskConfig};
use crate::model::{self, DangerMeter, FairValue, MatchState};
use crate::position::{Fill, FixtureBook, Leg, Outcome, PositionManager};
use crate::quoting::{self, MarketQuote, QuoteContext};
use crate::txline::{OddsSnapshot, ScoreAction, ScoreUpdate};

struct FixtureState {
    market_odds: Option<(f64, f64, f64)>,
    /// TxLINE's `InRunning` flag from the most recent odds event. Starts
    /// `false` so a fixture never gets quoted on pre-match odds alone —
    /// this is an in-play market maker, not a pre-match one.
    in_running: bool,
    match_state: MatchState,
    danger: DangerMeter,
    last_goal_ms: u64,
    last_event_ms: u64,
    /// Real wall-clock time this fixture last received any event. Used only
    /// to detect fixtures whose match has ended (the recording stops
    /// growing) even though the engine gets no explicit "match over" signal.
    last_seen_wallclock: Instant,
    /// True once TxLINE sent `game_finalised` — the result is official and
    /// the book is settled.
    finished: bool,
    /// On-chain audit of the settled score (see `solana.rs`).
    verification: Option<VerificationStatus>,
    fair: Option<FairValue>,
    quote: Option<MarketQuote>,
}

/// Outcome of auditing a settlement against the Merkle root TxODDS anchors
/// on Solana.
#[derive(Debug, Clone, PartialEq)]
pub enum VerificationStatus {
    Pending,
    /// Both final-score stats proved against the on-chain root, at this slot.
    Verified { slot: u64 },
    Failed { reason: String },
}

/// A settlement queued for on-chain verification by the background verifier.
#[derive(Debug, Clone)]
pub struct SettlementToVerify {
    pub fixture_id: i64,
    pub seq: u64,
    pub home_goals: u8,
    pub away_goals: u8,
    pub attempts: u32,
}

/// One settled match in the portfolio's history — the equity curve is
/// `capital_after` over these, in settlement order.
#[derive(Debug, Clone)]
pub struct SettledMatch {
    pub fixture_id: i64,
    pub timestamp_ms: u64,
    pub home_goals: u8,
    pub away_goals: u8,
    pub result: Leg,
    pub trades: u32,
    pub realized_pnl: f64,
    pub capital_after: f64,
}

impl Default for FixtureState {
    fn default() -> Self {
        Self {
            market_odds: None,
            in_running: false,
            match_state: MatchState::default(),
            danger: DangerMeter::new(),
            last_goal_ms: 0,
            last_event_ms: 0,
            last_seen_wallclock: Instant::now(),
            finished: false,
            verification: None,
            fair: None,
            quote: None,
        }
    }
}

pub struct Engine {
    fixtures: HashMap<i64, FixtureState>,
    positions: PositionManager,
    quoting_cfg: QuotingConfig,
    risk_cfg: RiskConfig,
    /// Settlements awaiting on-chain verification, drained by the verifier.
    pending_verifications: Vec<SettlementToVerify>,
    /// Every settled match in order — the portfolio's equity curve.
    history: Vec<SettledMatch>,
}

impl Engine {
    pub fn new(quoting_cfg: QuotingConfig, risk_cfg: RiskConfig) -> Self {
        Self {
            fixtures: HashMap::new(),
            positions: PositionManager::new(risk_cfg.capital_usdc),
            quoting_cfg,
            risk_cfg,
            pending_verifications: Vec::new(),
            history: Vec::new(),
        }
    }

    pub fn on_odds(&mut self, odds: &OddsSnapshot) {
        let ts = odds.timestamp_ms;
        let fx = self.fixtures.entry(odds.fixture_id).or_default();
        fx.market_odds = Some((odds.home_odds, odds.draw_odds, odds.away_odds));
        fx.in_running = odds.in_running;
        fx.last_event_ms = ts;
        fx.last_seen_wallclock = Instant::now();
        self.recompute(odds.fixture_id);
    }

    pub fn on_score(&mut self, update: &ScoreUpdate) {
        let fid = update.fixture_id;
        let ts = update.timestamp_ms;
        let fx = self.fixtures.entry(fid).or_default();
        // TxLINE zeroes Clock.Seconds in the full-time `clock_adjustment`
        // event, and ~1% of live events omit Clock entirely (parsed as 0).
        // A live match clock never returns to exactly 0:00, so keep the
        // established clock instead of regressing the displayed minute.
        let prev_clock = fx.match_state.clock_seconds;
        fx.match_state = update.match_state.clone();
        if fx.match_state.clock_seconds == 0 && prev_clock > 0 {
            fx.match_state.clock_seconds = prev_clock;
        }
        fx.danger.push(danger_action_key(&update.action), ts);
        if matches!(update.action, ScoreAction::Goal) {
            fx.last_goal_ms = ts;
        }
        fx.last_event_ms = ts;
        fx.last_seen_wallclock = Instant::now();

        if matches!(update.action, ScoreAction::GameFinalised) {
            fx.in_running = false; // the result is official — stop quoting
            fx.finished = true;
            let first_finalisation = fx.verification.is_none();
            if first_finalisation {
                fx.verification = Some(VerificationStatus::Pending);
                self.pending_verifications.push(SettlementToVerify {
                    fixture_id: fid,
                    seq: update.seq,
                    home_goals: update.home_goals,
                    away_goals: update.away_goals,
                    attempts: 0,
                });
            }
            let outcome = final_outcome(&fx.match_state, update.shootout_goals);
            let pnl = self.positions.settle_fixture(fid, outcome);
            if first_finalisation {
                let trades = self.positions.book(fid).map(|b| {
                    b.home.fill_count + b.draw.fill_count + b.away.fill_count
                        + b.over25.fill_count + b.under25.fill_count
                }).unwrap_or(0);
                self.history.push(SettledMatch {
                    fixture_id: fid,
                    timestamp_ms: ts,
                    home_goals: update.home_goals,
                    away_goals: update.away_goals,
                    result: outcome.result,
                    trades,
                    realized_pnl: pnl,
                    capital_after: self.positions.capital_usdc,
                });
            }
            tracing::info!(
                "Fixture {fid} finalised {}-{} — settled {:?} for {pnl:+.2} USDC realized",
                update.home_goals, update.away_goals, outcome.result
            );
        }

        self.recompute(fid);
    }

    fn recompute(&mut self, fixture_id: i64) {
        let cfg = &self.quoting_cfg;
        let Some(fx) = self.fixtures.get_mut(&fixture_id) else { return };
        let Some((h, d, a)) = fx.market_odds else { return };

        let market = model::MarketOdds { home: h, draw: d, away: a };
        let fair = model::fair_value(&market, &fx.match_state);

        let danger_score = fx.danger.score(fx.last_event_ms);
        let ms_since_goal = if fx.last_goal_ms == 0 {
            0
        } else {
            fx.last_event_ms.saturating_sub(fx.last_goal_ms)
        };

        let ctx = QuoteContext {
            fair: &fair,
            market_home: h,
            market_draw: d,
            market_away: a,
            danger_score,
            state: &fx.match_state,
            ms_since_goal,
            in_running: fx.in_running,
        };
        let quote = quoting::compute_quote(&ctx, cfg);

        fx.fair = Some(fair);
        fx.quote = Some(quote);
    }

    pub fn quote(&self, fixture_id: i64) -> Option<&MarketQuote> {
        self.fixtures.get(&fixture_id).and_then(|fx| fx.quote.as_ref())
    }

    pub fn fair_value(&self, fixture_id: i64) -> Option<&FairValue> {
        self.fixtures.get(&fixture_id).and_then(|fx| fx.fair.as_ref())
    }

    pub fn match_state(&self, fixture_id: i64) -> Option<&MatchState> {
        self.fixtures.get(&fixture_id).map(|fx| &fx.match_state)
    }

    /// TxLINE's `InRunning` flag from the most recent odds event — lets
    /// callers explain *why* a fixture isn't being quoted (pre-match vs
    /// penalties vs no odds seen yet).
    pub fn is_in_running(&self, fixture_id: i64) -> bool {
        self.fixtures.get(&fixture_id).map(|fx| fx.in_running).unwrap_or(false)
    }

    /// True once this fixture's `game_finalised` event was seen and its
    /// book settled.
    pub fn is_finished(&self, fixture_id: i64) -> bool {
        self.fixtures.get(&fixture_id).map(|fx| fx.finished).unwrap_or(false)
    }

    /// On-chain verification state of this fixture's settlement, if any.
    pub fn verification(&self, fixture_id: i64) -> Option<&VerificationStatus> {
        self.fixtures.get(&fixture_id).and_then(|fx| fx.verification.as_ref())
    }

    /// Drains the settlements queued for on-chain verification.
    pub fn take_pending_verifications(&mut self) -> Vec<SettlementToVerify> {
        std::mem::take(&mut self.pending_verifications)
    }

    /// Re-queues a verification that failed transiently (RPC hiccup).
    pub fn requeue_verification(&mut self, v: SettlementToVerify) {
        self.pending_verifications.push(v);
    }

    /// Records the on-chain verification outcome for a settled fixture.
    pub fn set_verification(&mut self, fixture_id: i64, status: VerificationStatus) {
        if let Some(fx) = self.fixtures.get_mut(&fixture_id) {
            fx.verification = Some(status);
        }
    }

    /// Settled matches in settlement order — the portfolio's equity curve.
    pub fn settlement_history(&self) -> &[SettledMatch] {
        &self.history
    }

    /// Starting trading capital, the equity curve's origin.
    pub fn starting_capital(&self) -> f64 {
        self.risk_cfg.capital_usdc
    }

    /// Real wall-clock seconds since this fixture's last event — `None` if
    /// the engine has never seen it. A fixture whose match has ended (or
    /// whose recording has simply stopped) stops receiving events entirely,
    /// so this climbs unboundedly instead of resetting like `ms_since_goal`.
    pub fn seconds_since_last_update(&self, fixture_id: i64) -> Option<u64> {
        self.fixtures.get(&fixture_id).map(|fx| fx.last_seen_wallclock.elapsed().as_secs())
    }

    pub fn fixture_ids(&self) -> impl Iterator<Item = &i64> {
        self.fixtures.keys()
    }

    /// (fixture_id, match_state, in_running) for every fixture the engine
    /// has seen — for persisting a restart-recovery snapshot. Score events
    /// can be sparse (nothing happens during a half-time break, say), so
    /// after a fast restart that skips replaying old history via saved
    /// offsets, a fixture can otherwise sit at the *default* match state
    /// (0-0, kickoff) — visibly wrong, and silently wrong for pricing too —
    /// until the next score event happens to arrive, which might be
    /// minutes away.
    pub fn snapshot_match_states(&self) -> Vec<(i64, MatchState, bool)> {
        self.fixtures.iter()
            .map(|(&id, fx)| (id, fx.match_state.clone(), fx.in_running))
            .collect()
    }

    /// Restores a fixture's match state from a snapshot, without pretending
    /// an event just happened — `recompute` still runs so a quote is ready
    /// once odds are seen too, mirroring what `on_score` does.
    pub fn seed_match_state(&mut self, fixture_id: i64, match_state: MatchState, in_running: bool) {
        let fx = self.fixtures.entry(fixture_id).or_default();
        fx.match_state = match_state;
        fx.in_running = in_running;
        self.recompute(fixture_id);
    }

    pub fn apply_fill(&mut self, fill: &Fill) {
        self.positions.apply_fill(fill);
    }

    /// Applies `fill` only if it doesn't push total exposure past
    /// `RiskConfig.max_exposure_pct`. Returns whether it was accepted —
    /// this is how the bot declines a trade once it's out of risk capacity.
    pub fn try_apply_fill(&mut self, fill: &Fill) -> bool {
        if self.positions.would_breach_max_exposure(fill, &self.risk_cfg) {
            return false;
        }
        self.positions.apply_fill(fill);
        true
    }

    pub fn book(&self, fixture_id: i64) -> Option<&FixtureBook> {
        self.positions.book(fixture_id)
    }

    pub fn positions(&self) -> &PositionManager {
        &self.positions
    }

    /// Fixtures with at least one applied fill — independent of `fixture_ids`,
    /// which only reflects fixtures with market data.
    pub fn position_fixture_ids(&self) -> impl Iterator<Item = &i64> {
        self.positions.fixture_ids()
    }
}

/// The official resolution of a finished tie. Goals decide 1X2; a tie still
/// level after extra time falls to the penalty shootout when the final event
/// carries one, and only a genuinely drawn match (group stage) settles as
/// Draw. Over/Under 2.5 counts the cumulative goals, which exclude the
/// shootout by construction.
fn final_outcome(state: &MatchState, shootout_goals: Option<(u8, u8)>) -> Outcome {
    let (h, a) = (state.home_goals, state.away_goals);
    let result = if h > a {
        Leg::Home
    } else if a > h {
        Leg::Away
    } else {
        match shootout_goals {
            Some((ph, pa)) if ph > pa => Leg::Home,
            Some((ph, pa)) if pa > ph => Leg::Away,
            _ => Leg::Draw,
        }
    };
    Outcome { result, over25: h as u32 + a as u32 >= 3 }
}

/// Maps a TxLINE score action to the danger-meter's weighted action key.
/// Only `Other` actions carry weight (e.g. "shot", "corner"); the named
/// variants (goal, cards, kickoff, substitution) are unweighted in
/// `model::action_weight`, so mapping them to "" is equivalent.
fn danger_action_key(action: &ScoreAction) -> &str {
    match action {
        ScoreAction::Other(s) => s.as_str(),
        _ => "",
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MatchPhase;
    use crate::position::{Direction, Leg};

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

    fn odds(fixture_id: i64, ts: u64) -> OddsSnapshot {
        OddsSnapshot {
            fixture_id,
            home_odds: 1.80,
            draw_odds: 3.20,
            away_odds: 8.00,
            in_running: true,
            timestamp_ms: ts,
        }
    }

    fn score(fixture_id: i64, ts: u64, action: ScoreAction, clock_seconds: u32) -> ScoreUpdate {
        ScoreUpdate {
            fixture_id,
            home_goals: 0,
            away_goals: 0,
            clock_seconds,
            action,
            match_state: MatchState {
                home_goals: 0,
                away_goals: 0,
                clock_seconds,
                phase: MatchPhase::Regular,
            },
            timestamp_ms: ts,
            shootout_goals: None,
            seq: 0,
        }
    }

    #[test]
    fn test_game_finalised_settles_book_and_stops_quoting() {
        use crate::position::Direction;
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.on_odds(&odds(1, 1000));
        assert!(engine.try_apply_fill(&Fill {
            fixture_id: 1, leg: Leg::Home, direction: Direction::Long,
            probability: 0.50, stake: 50.0, timestamp_ms: 1000,
        }));

        // 1-0 to the home side, then the final whistle.
        let mut fin = score(1, 2000, ScoreAction::GameFinalised, 5700);
        fin.match_state.home_goals = 1;
        fin.home_goals = 1;
        engine.on_score(&fin);

        // Long 50 @ 0.50 on Home, home won: realized = 50 × (1/0.5 − 1) = +50.
        assert!((engine.positions().realized_pnl - 50.0).abs() < 1e-9,
            "realized={}", engine.positions().realized_pnl);
        assert!(!engine.is_in_running(1), "finished fixture must stop quoting");

        // A duplicate finalisation event must not settle twice.
        engine.on_score(&fin);
        assert!((engine.positions().realized_pnl - 50.0).abs() < 1e-9);

        // Exactly one history entry, carrying the post-settlement capital.
        let history = engine.settlement_history();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].fixture_id, 1);
        assert_eq!(history[0].trades, 1);
        assert!((history[0].realized_pnl - 50.0).abs() < 1e-9);
        assert!((history[0].capital_after - 1050.0).abs() < 1e-9);
    }

    #[test]
    fn test_final_outcome_resolution() {
        let state = |h, a| MatchState { home_goals: h, away_goals: a, clock_seconds: 5700, phase: MatchPhase::Regular };
        assert_eq!(final_outcome(&state(2, 1), None).result, Leg::Home);
        assert!(final_outcome(&state(2, 1), None).over25);
        assert_eq!(final_outcome(&state(0, 0), None).result, Leg::Draw);
        assert!(!final_outcome(&state(0, 0), None).over25);
        // Level after 120' — shootout decides the winner, not a Draw.
        assert_eq!(final_outcome(&state(1, 1), Some((2, 3))).result, Leg::Away);
        assert_eq!(final_outcome(&state(1, 1), Some((4, 2))).result, Leg::Home);
    }

    #[test]
    fn test_zero_clock_does_not_reset_established_clock() {
        // TxLINE sends a `clock_adjustment` with Clock.Seconds=0 at full time,
        // and ~1% of live score events carry no Clock at all (parsed as 0).
        // Neither may drag an established match clock back to minute 0.
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.on_score(&score(1, 1000, ScoreAction::Goal, 5700));
        engine.on_score(&score(1, 2000, ScoreAction::Other("clock_adjustment".into()), 0));
        assert_eq!(engine.match_state(1).unwrap().clock_seconds, 5700);

        // A genuine (non-zero) backwards adjustment must still be applied.
        engine.on_score(&score(1, 3000, ScoreAction::Other("clock_adjustment".into()), 5640));
        assert_eq!(engine.match_state(1).unwrap().clock_seconds, 5640);
    }

    #[test]
    fn test_no_quote_before_odds_seen() {
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.on_score(&score(1, 1000, ScoreAction::Kickoff, 0));
        assert!(engine.quote(1).is_none(), "no quote until odds seen");
    }

    #[test]
    fn test_quote_appears_after_odds() {
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.on_odds(&odds(1, 1000));
        let q = engine.quote(1).expect("quote should exist");
        assert!(!q.skip);
        let fv = engine.fair_value(1).unwrap();
        assert!((fv.home_win + fv.draw + fv.away_win - 1.0).abs() < 0.01);
    }

    #[test]
    fn test_no_quote_on_pre_match_odds() {
        // TxLINE broadcasts odds before kickoff too (InRunning=false) — an
        // in-play market maker must not quote or let the taker trade on those.
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.on_odds(&OddsSnapshot {
            fixture_id: 1, home_odds: 1.80, draw_odds: 3.20, away_odds: 8.00,
            in_running: false, timestamp_ms: 1000,
        });
        let q = engine.quote(1).expect("quote entry should exist");
        assert!(q.skip, "must not quote pre-match odds");
        assert!(!engine.is_in_running(1));
    }

    #[test]
    fn test_quoting_stops_when_in_running_drops_mid_match() {
        // e.g. a half-time break — TxLINE flips InRunning back to false and
        // the bot must stop quoting until it flips true again.
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.on_odds(&odds(1, 1000));
        assert!(!engine.quote(1).unwrap().skip);

        engine.on_odds(&OddsSnapshot {
            fixture_id: 1, home_odds: 1.80, draw_odds: 3.20, away_odds: 8.00,
            in_running: false, timestamp_ms: 2000,
        });
        assert!(engine.quote(1).unwrap().skip, "should stop quoting once InRunning drops");

        engine.on_odds(&odds(1, 3000));
        assert!(!engine.quote(1).unwrap().skip, "should resume once InRunning is true again");
    }

    #[test]
    fn test_score_update_widens_spread_via_danger() {
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.on_odds(&odds(1, 1000));
        let baseline_spread = engine.quote(1).unwrap().half_spread;

        for i in 0..3 {
            let ts = 2000 + i * 100;
            engine.on_score(&score(1, ts, ScoreAction::Other("shot".to_string()), 600));
        }

        let hot_spread = engine.quote(1).unwrap().half_spread;
        assert!(hot_spread > baseline_spread, "hot={hot_spread:.4} baseline={baseline_spread:.4}");
    }

    #[test]
    fn test_goal_triggers_post_goal_widening() {
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.on_odds(&odds(1, 1000));
        engine.on_score(&score(1, 1500, ScoreAction::Goal, 610));
        // Odds refresh a few seconds later, still inside the 120s post-goal blackout.
        engine.on_odds(&odds(1, 6000));
        let q = engine.quote(1).unwrap();
        assert!(
            q.multipliers.phase >= test_quoting_cfg().post_goal_mult,
            "phase mult should reflect post-goal blackout: {:.2}",
            q.multipliers.phase
        );
    }

    #[test]
    fn test_apply_fill_updates_book() {
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.apply_fill(&Fill {
            fixture_id: 1,
            leg: Leg::Home,
            direction: Direction::Long,
            probability: 0.5,
            stake: 100.0,
            timestamp_ms: 1000,
        });
        let book = engine.book(1).expect("book should exist");
        assert!((book.home.net_stake - 100.0).abs() < 1e-9);
    }

    #[test]
    fn test_fixture_ids_tracks_seen_fixtures() {
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.on_odds(&odds(1, 1000));
        engine.on_odds(&odds(2, 1000));
        let mut ids: Vec<i64> = engine.fixture_ids().copied().collect();
        ids.sort();
        assert_eq!(ids, vec![1, 2]);
    }

    #[test]
    fn test_seconds_since_last_update() {
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        assert_eq!(engine.seconds_since_last_update(1), None, "unseen fixture");

        engine.on_odds(&odds(1, 1000));
        assert_eq!(engine.seconds_since_last_update(1), Some(0), "just seen, real time");
    }

    #[test]
    fn test_seed_match_state_survives_restart_without_a_score_event() {
        // Simulates a fast restart during a half-time break: odds keep
        // flowing (kickoff), but no score event has arrived — the seeded
        // state must win over the engine's own (0-0, kickoff) default.
        let halftime = MatchState {
            home_goals: 0, away_goals: 1, clock_seconds: 2700, phase: MatchPhase::Regular,
        };
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.seed_match_state(1, halftime.clone(), true);
        engine.on_odds(&odds(1, 1000)); // odds arrive first after restart, no score yet

        let state = engine.match_state(1).unwrap();
        assert_eq!(state.away_goals, 1, "seeded score must not be lost on the next odds event");
        assert_eq!(state.clock_seconds, 2700);
        assert!(!engine.quote(1).unwrap().skip, "seeded in_running=true must let quoting resume");
    }

    #[test]
    fn test_snapshot_match_states_round_trips() {
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.on_odds(&odds(1, 1000));
        engine.on_score(&score(1, 1000, ScoreAction::Goal, 600));

        let snapshot = engine.snapshot_match_states();
        assert_eq!(snapshot.len(), 1);
        let (id, state, in_running) = &snapshot[0];
        assert_eq!(*id, 1);
        assert_eq!(state.clock_seconds, 600);
        assert!(*in_running);
    }
}
