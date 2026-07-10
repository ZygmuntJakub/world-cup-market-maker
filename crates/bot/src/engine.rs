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
use crate::model::{self, DangerMeter, FairValue, MatchPhase, MatchState};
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
    /// (event_ts, danger score) samples for the volatility sparkline.
    danger_history: std::collections::VecDeque<(u64, f64)>,
    /// Latest Polymarket midpoints for this fixture's three legs — the
    /// live-venue benchmark our fair value is compared against.
    polymarket: Option<crate::polymarket::PolyPrices>,
    /// Recent PM mids [(event ts, [h,d,a])] from the analytics sample
    /// stream — the venue-shock trigger's lookback window.
    pm_history: std::collections::VecDeque<(u64, [f64; 3])>,
    /// Our own fair at recent recomputes — "were we quiet" evidence.
    fair_history: std::collections::VecDeque<(u64, [f64; 3])>,
    /// An active venue shock: the venue repriced sharply while our fair sat
    /// still, so quotes are defensively widened until we catch up.
    venue_shock: Option<VenueShock>,
    /// When the last shock cleared (event time) — refractory bookkeeping.
    shock_cleared_ms: u64,
    /// Event-time milliseconds this fixture spent in-play / actually quoted —
    /// quote uptime is the market maker's "we don't pull markets" metric.
    inplay_ms: u64,
    quoting_ms: u64,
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

/// What a tape entry describes — match events interleaved with our own
/// trading actions, the way a desk reads a session.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TapeKind {
    Goal,
    Card,
    Kickoff,
    Phase,
    Penalty,
    Finalised,
    Fill,
    FillRejected,
    Settlement,
    Verified,
    VerifyFailed,
    Notarised,
    VenueShock,
}

/// One entry on the global tape.
#[derive(Debug, Clone)]
pub struct TapeEvent {
    pub fixture_id: i64,
    pub timestamp_ms: u64,
    pub minute: u32,
    pub home_goals: u8,
    pub away_goals: u8,
    pub kind: TapeKind,
    pub detail: String,
}

/// Global tape capacity — ~20 concurrent fixtures × a full match of events.
const TAPE_CAP: usize = 4000;
/// Danger sparkline: one sample at most every this many event-ms.
const DANGER_SAMPLE_MS: u64 = 15_000;
/// Danger sparkline length per fixture.
const DANGER_HISTORY_CAP: usize = 48;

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
            danger_history: std::collections::VecDeque::new(),
            polymarket: None,
            pm_history: std::collections::VecDeque::new(),
            fair_history: std::collections::VecDeque::new(),
            venue_shock: None,
            shock_cleared_ms: 0,
            inplay_ms: 0,
            quoting_ms: 0,
            fair: None,
            quote: None,
        }
    }
}

/// One active venue shock (see `Engine::on_pm_sample`).
#[derive(Debug, Clone)]
struct VenueShock {
    fired_at_ms: u64,
    /// Our fair at fire time — the shock clears once fair moves enough
    /// from here (we caught up) or times out.
    fair_at_fire: [f64; 3],
}

// Venue-shock parameters validated by scripts/analysis/venue_shock_backtest.py
// (87% of score changes caught, median 72s early warning at θ=0.05; the θ
// itself lives in config). Times are event time — never the wall clock.
const SHOCK_LOOKBACK_MS: u64 = 30_000;
const SHOCK_HISTORY_MS: u64 = 180_000;
const SHOCK_MAX_MS: u64 = 120_000;
const SHOCK_REFRACTORY_MS: u64 = 30_000;
const SHOCK_CATCHUP_FRAC: f64 = 0.75;
const SHOCK_MAX_PM_SPREAD: f64 = 0.05;
/// Era gate: 2026-07-10 18:00:00 UTC — the feature's deployment time.
/// Events before it can never fire a shock, so rebuilding the tournament
/// history yields the exact P&L already notarized on-chain; a retroactive
/// quote change would (correctly) halt the notary on a forked chain.
const VENUE_SHOCK_ACTIVE_FROM_MS: u64 = 1_783_706_400_000;

/// Era gate for the extreme-probability quote band (see quoting.rs):
/// 2026-07-10 20:00:00 UTC. Same discipline as the venue-shock gate — the
/// restated v2 chain covers history rebuilt *without* the band, so the band
/// must not reshape pre-activation fills.
const QUOTE_BAND_ACTIVE_FROM_MS: u64 = 1_783_713_600_000;

/// Largest per-leg absolute difference between two probability triples.
fn max_leg_move(a: &[f64; 3], b: &[f64; 3]) -> f64 {
    a.iter().zip(b.iter()).map(|(x, y)| (x - y).abs()).fold(0.0, f64::max)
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
    /// fixture_id → devnet tx signature of the track-record memo, set by
    /// the notary task once its memo lands (see `notary.rs`).
    notarizations: HashMap<i64, String>,
    /// Match events interleaved with our fills, settlements, and audits.
    tape: std::collections::VecDeque<TapeEvent>,
    /// Bumped on every state change — cheap change detection for the SSE
    /// broadcaster.
    revision: u64,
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
            notarizations: HashMap::new(),
            tape: std::collections::VecDeque::new(),
            revision: 0,
        }
    }

    fn push_tape(&mut self, ev: TapeEvent) {
        if self.tape.len() >= TAPE_CAP {
            self.tape.pop_front();
        }
        self.tape.push_back(ev);
    }

    /// Accrues event-time into the in-play / actually-quoted counters, using
    /// the state as it was *before* the event at `ts` arrived.
    fn accrue_uptime(fx: &mut FixtureState, ts: u64) {
        let prev = fx.last_event_ms;
        if prev > 0 && ts > prev && fx.in_running {
            let delta = ts - prev;
            fx.inplay_ms += delta;
            if fx.quote.as_ref().is_some_and(|q| !q.skip) {
                fx.quoting_ms += delta;
            }
        }
    }

    pub fn on_odds(&mut self, odds: &OddsSnapshot) {
        let ts = odds.timestamp_ms;
        self.revision += 1;
        let fx = self.fixtures.entry(odds.fixture_id).or_default();
        Self::accrue_uptime(fx, ts);
        fx.market_odds = Some((odds.home_odds, odds.draw_odds, odds.away_odds));
        fx.in_running = odds.in_running;
        fx.last_event_ms = ts;
        fx.last_seen_wallclock = Instant::now();
        self.recompute(odds.fixture_id);
    }

    pub fn on_score(&mut self, update: &ScoreUpdate) {
        let fid = update.fixture_id;
        let ts = update.timestamp_ms;
        self.revision += 1;
        let fx = self.fixtures.entry(fid).or_default();
        Self::accrue_uptime(fx, ts);
        // TxLINE zeroes Clock.Seconds in the full-time `clock_adjustment`
        // event, and ~1% of live events omit Clock entirely (parsed as 0).
        // A live match clock never returns to exactly 0:00, so keep the
        // established clock instead of regressing the displayed minute.
        let prev_clock = fx.match_state.clock_seconds;
        let prev_phase = fx.match_state.phase.clone();
        let prev_reg = fx.match_state.regulation_goals
            .or_else(|| (prev_phase != MatchPhase::Regular)
                .then_some((fx.match_state.home_goals, fx.match_state.away_goals)));
        fx.match_state = update.match_state.clone();
        if fx.match_state.clock_seconds == 0 && prev_clock > 0 {
            fx.match_state.clock_seconds = prev_clock;
        }
        // Freeze the regulation score the moment the phase leaves Regular:
        // the 90-minute markets (1X2, O/U 2.5) are determined by it, no
        // matter what happens in extra time or the shootout. The first
        // non-Regular event's counters are exactly the 90-minute score
        // (extra time hasn't scored yet); later events must not move it.
        fx.match_state.regulation_goals = if fx.match_state.phase == MatchPhase::Regular {
            None
        } else {
            prev_reg.or(Some((fx.match_state.home_goals, fx.match_state.away_goals)))
        };
        fx.danger.push(danger_action_key(&update.action), ts);
        if matches!(update.action, ScoreAction::Goal) {
            fx.last_goal_ms = ts;
        }
        fx.last_event_ms = ts;
        fx.last_seen_wallclock = Instant::now();

        // The tape: match events worth a desk's attention.
        let minute = fx.match_state.minute();
        let (h, a) = (fx.match_state.home_goals, fx.match_state.away_goals);
        let tape_entry = match &update.action {
            ScoreAction::Goal => Some((TapeKind::Goal, format!("GOAL — {h}-{a}"))),
            ScoreAction::YellowCard => Some((TapeKind::Card, "yellow card".into())),
            ScoreAction::RedCard => Some((TapeKind::Card, "RED CARD".into())),
            ScoreAction::Kickoff => Some((TapeKind::Kickoff, "kickoff".into())),
            ScoreAction::PenaltyOutcome { scored } => Some((
                TapeKind::Penalty,
                if *scored { "penalty scored".into() } else { "penalty missed".into() },
            )),
            ScoreAction::GameFinalised => Some((TapeKind::Finalised, format!("full time — {h}-{a} official"))),
            ScoreAction::Substitution | ScoreAction::Other(_) => None,
        };
        // Post-shootout StatusIds map back to Regular — that "transition"
        // is a wire artifact, not a phase a trader cares about.
        let real_transition = fx.match_state.phase != prev_phase
            && !(prev_phase == MatchPhase::Penalties && fx.match_state.phase == MatchPhase::Regular);
        let phase_entry = real_transition.then(|| {
            (TapeKind::Phase, format!("{:?} → {:?}", prev_phase, fx.match_state.phase))
        });
        for (kind, detail) in tape_entry.into_iter().chain(phase_entry) {
            self.push_tape(TapeEvent {
                fixture_id: fid, timestamp_ms: ts, minute,
                home_goals: h, away_goals: a, kind, detail,
            });
        }
        let fx = self.fixtures.get_mut(&fid).expect("fixture just inserted");

        if matches!(update.action, ScoreAction::GameFinalised) {
            fx.in_running = false; // the result is official — stop quoting
            fx.finished = true;
            // The Score.Total breakdown is the official result (display).
            // The Stats counters can retain a VAR-disallowed goal (seen
            // live) — never trust them when the official figures exist.
            let (oh, oa) = update.official_goals
                .unwrap_or((update.home_goals, update.away_goals));
            let var_discrepancy = (oh, oa) != (update.home_goals, update.away_goals);
            fx.match_state.home_goals = oh;
            fx.match_state.away_goals = oa;
            // Settlement authority: the 90-minute score (Score H1+H2).
            // 1X2 and O/U 2.5 are 90-minute markets — both TxLINE's and
            // Polymarket's live prices confirm it (draw → ~1.0 after a
            // drawn FT). Fallbacks: engine-frozen regulation score (phase
            // transition), then the official total, then feed counters.
            let (rh, ra) = update.regulation_goals
                .or(fx.match_state.regulation_goals)
                .unwrap_or((oh, oa));

            let first_finalisation = fx.verification.is_none();
            if first_finalisation {
                fx.verification = Some(VerificationStatus::Pending);
                // The on-chain audit proves the *feed counters* were
                // anchored untampered — pass what TxLINE sent, not our
                // VAR-corrected result.
                self.pending_verifications.push(SettlementToVerify {
                    fixture_id: fid,
                    seq: update.seq,
                    home_goals: update.home_goals,
                    away_goals: update.away_goals,
                    attempts: 0,
                });
            }
            let outcome = final_outcome(rh, ra);
            let pnl = self.positions.settle_fixture(fid, outcome);
            if first_finalisation {
                let trades = self.positions.book(fid).map(|b| {
                    b.home.fill_count + b.draw.fill_count + b.away.fill_count
                        + b.over25.fill_count + b.under25.fill_count
                }).unwrap_or(0);
                self.history.push(SettledMatch {
                    fixture_id: fid,
                    timestamp_ms: ts,
                    home_goals: rh,
                    away_goals: ra,
                    result: outcome.result,
                    trades,
                    realized_pnl: pnl,
                    capital_after: self.positions.capital_usdc,
                });
            }
            tracing::info!(
                "Fixture {fid} finalised {oh}-{oa} (90': {rh}-{ra}) — settled {:?} for {pnl:+.2} USDC realized",
                outcome.result
            );
            if var_discrepancy {
                tracing::warn!(
                    "Fixture {fid}: official Score.Total {oh}-{oa} differs from Stats counters {}-{} \
                     (VAR-disallowed goal retained in Stats) — settled at the official result",
                    update.home_goals, update.away_goals
                );
            }
            if first_finalisation {
                if var_discrepancy {
                    self.push_tape(TapeEvent {
                        fixture_id: fid, timestamp_ms: ts, minute,
                        home_goals: oh, away_goals: oa,
                        kind: TapeKind::Phase,
                        detail: format!(
                            "official result {oh}-{oa} overrides feed counters {}-{} (VAR)",
                            update.home_goals, update.away_goals
                        ),
                    });
                }
                self.push_tape(TapeEvent {
                    fixture_id: fid, timestamp_ms: ts, minute,
                    home_goals: oh, away_goals: oa,
                    kind: TapeKind::Settlement,
                    detail: format!("book settled {:?} · {pnl:+.2} USDC realized", outcome.result),
                });
            }
        }

        self.recompute(fid);
    }

    fn recompute(&mut self, fixture_id: i64) {
        let cfg = &self.quoting_cfg;
        let Some(fx) = self.fixtures.get_mut(&fixture_id) else { return };
        let Some((h, d, a)) = fx.market_odds else { return };

        let market = model::MarketOdds { home: h, draw: d, away: a };
        let fair = model::fair_value(&market, &fx.match_state);

        // Track our own fair over event time — the venue-shock trigger
        // needs "did WE move" evidence over the same lookback it applies
        // to the venue.
        let now = fx.last_event_ms;
        let fair_now = [fair.home_win, fair.draw, fair.away_win];
        if fx.fair_history.back().is_none_or(|(t, _)| now > *t) {
            fx.fair_history.push_back((now, fair_now));
            while fx.fair_history.front().is_some_and(|(t, _)| now.saturating_sub(*t) > SHOCK_HISTORY_MS) {
                fx.fair_history.pop_front();
            }
        }

        // An active shock clears when our fair has caught up with the move
        // the venue front-ran (or the timeout passes) — checked here, in
        // event time, so live and replay behave identically.
        if let Some(shock) = &fx.venue_shock {
            let caught_up = max_leg_move(&fair_now, &shock.fair_at_fire)
                >= SHOCK_CATCHUP_FRAC * cfg.venue_shock_theta;
            let timed_out = now.saturating_sub(shock.fired_at_ms) >= SHOCK_MAX_MS;
            if caught_up || timed_out {
                fx.venue_shock = None;
                fx.shock_cleared_ms = now;
            }
        }
        let venue_shock = if fx.venue_shock.is_some() { cfg.venue_shock_mult } else { 1.0 };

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
            venue_shock,
            band_active: now >= QUOTE_BAND_ACTIVE_FROM_MS,
        };
        let quote = quoting::compute_quote(&ctx, cfg);

        // Sample the danger meter for the volatility sparkline, throttled
        // in event time so a quiet spell doesn't flood the buffer.
        let due = fx.danger_history.back()
            .is_none_or(|(t, _)| fx.last_event_ms.saturating_sub(*t) >= DANGER_SAMPLE_MS);
        if due && fx.in_running {
            if fx.danger_history.len() >= DANGER_HISTORY_CAP {
                fx.danger_history.pop_front();
            }
            fx.danger_history.push_back((fx.last_event_ms, danger_score));
        }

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
        self.revision += 1;
        let (kind, detail) = match &status {
            VerificationStatus::Verified { slot } =>
                (TapeKind::Verified, format!("score verified on Solana · slot {slot}")),
            VerificationStatus::Failed { reason } =>
                (TapeKind::VerifyFailed, format!("on-chain verification failed: {reason}")),
            VerificationStatus::Pending => (TapeKind::Verified, String::new()),
        };
        if let Some(fx) = self.fixtures.get_mut(&fixture_id) {
            let (minute, h, a) = (fx.match_state.minute(), fx.match_state.home_goals, fx.match_state.away_goals);
            let ts = fx.last_event_ms;
            fx.verification = Some(status.clone());
            if !matches!(status, VerificationStatus::Pending) {
                self.push_tape(TapeEvent {
                    fixture_id, timestamp_ms: ts, minute,
                    home_goals: h, away_goals: a, kind, detail,
                });
            }
        }
    }

    /// Records the devnet memo that notarized this fixture's settlement and
    /// puts it on the tape. Idempotent per fixture — the notary re-syncs
    /// from the chain on restart and only reports each memo once.
    pub fn set_notarization(&mut self, fixture_id: i64, tx_signature: String) {
        self.revision += 1;
        let (kind, detail) = crate::notary::tape_detail(&tx_signature);
        self.notarizations.insert(fixture_id, tx_signature);
        if let Some(fx) = self.fixtures.get(&fixture_id) {
            let (minute, h, a) = (fx.match_state.minute(), fx.match_state.home_goals, fx.match_state.away_goals);
            let ts = fx.last_event_ms;
            self.push_tape(TapeEvent {
                fixture_id, timestamp_ms: ts, minute,
                home_goals: h, away_goals: a, kind, detail,
            });
        }
    }

    pub fn notarization(&self, fixture_id: i64) -> Option<&String> {
        self.notarizations.get(&fixture_id)
    }

    /// Tape entries for one fixture, oldest first.
    pub fn tape_for(&self, fixture_id: i64) -> Vec<&TapeEvent> {
        self.tape.iter().filter(|e| e.fixture_id == fixture_id).collect()
    }

    /// The most recent headline events across all fixtures (goals, results,
    /// settlements, audits), newest first — the alert ticker.
    pub fn recent_alerts(&self, limit: usize) -> Vec<&TapeEvent> {
        self.tape.iter().rev()
            .filter(|e| matches!(e.kind,
                TapeKind::Goal | TapeKind::Finalised | TapeKind::Settlement
                | TapeKind::Verified | TapeKind::VerifyFailed | TapeKind::FillRejected))
            .take(limit)
            .collect()
    }

    /// Danger-meter samples for the volatility sparkline, oldest first.
    pub fn danger_history(&self, fixture_id: i64) -> Vec<f64> {
        self.fixtures.get(&fixture_id)
            .map(|fx| fx.danger_history.iter().map(|(_, s)| *s).collect())
            .unwrap_or_default()
    }

    /// (actually-quoted ms, in-play ms) — quote uptime, the "we don't pull
    /// markets" metric.
    pub fn quote_uptime(&self, fixture_id: i64) -> (u64, u64) {
        self.fixtures.get(&fixture_id)
            .map(|fx| (fx.quoting_ms, fx.inplay_ms))
            .unwrap_or((0, 0))
    }

    /// Monotone state-change counter — cheap change detection for SSE.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Records the venue's latest midpoints for a fixture.
    pub fn set_polymarket(&mut self, fixture_id: i64, prices: crate::polymarket::PolyPrices) {
        if let Some(fx) = self.fixtures.get_mut(&fixture_id) {
            fx.polymarket = Some(prices);
            self.revision += 1;
        }
    }

    /// One recorded Polymarket sample flowing through the event stream —
    /// the venue-shock trigger. A sharp venue move while our own fair sat
    /// still means the venue saw something our pipeline hasn't (the markout
    /// study measured a median ≥46s venue lead after goals) — widen
    /// defensively before the stale quote gets picked off.
    ///
    /// Samples come from `recordings/analytics/` in tail *and* replay, so
    /// rebuild and demo replays reproduce live shocks bit for bit. The era
    /// gate keeps every event before activation shock-free: earlier
    /// settlements were already notarized on-chain, and their rebuilt P&L
    /// must keep hashing to the published chain.
    pub fn on_pm_sample(
        &mut self,
        fixture_id: i64,
        ts_ms: u64,
        pm: [f64; 3],
        pm_spreads: [Option<f64>; 3],
    ) {
        let theta = self.quoting_cfg.venue_shock_theta;
        let fair_quiet = self.quoting_cfg.venue_shock_fair_quiet;
        let Some(fx) = self.fixtures.get_mut(&fixture_id) else { return };

        fx.pm_history.push_back((ts_ms, pm));
        while fx.pm_history.front().is_some_and(|(t, _)| ts_ms.saturating_sub(*t) > SHOCK_HISTORY_MS) {
            fx.pm_history.pop_front();
        }

        if ts_ms < VENUE_SHOCK_ACTIVE_FROM_MS
            || !fx.in_running
            || fx.venue_shock.is_some()
            || ts_ms < fx.shock_cleared_ms + SHOCK_REFRACTORY_MS
        {
            return;
        }
        // Reference = the newest sample at least the lookback ago.
        let pm_ref = fx.pm_history.iter().rev()
            .find(|(t, _)| ts_ms.saturating_sub(*t) >= SHOCK_LOOKBACK_MS)
            .map(|(_, p)| *p);
        let fair_ref = fx.fair_history.iter().rev()
            .find(|(t, _)| ts_ms.saturating_sub(*t) >= SHOCK_LOOKBACK_MS)
            .map(|(_, f)| *f);
        let (Some(pm_ref), Some(fair_ref)) = (pm_ref, fair_ref) else { return };
        let Some(fair_now) = fx.fair.as_ref().map(|f| [f.home_win, f.draw, f.away_win]) else { return };

        let moves: Vec<f64> = pm.iter().zip(pm_ref.iter()).map(|(a, b)| (a - b).abs()).collect();
        let leg = (0..3).max_by(|&i, &j| moves[i].total_cmp(&moves[j])).unwrap_or(0);
        // A "jump" quoted through a wide/empty book is noise, not information.
        let spread_ok = pm_spreads[leg].is_none_or(|s| s <= SHOCK_MAX_PM_SPREAD);

        if moves[leg] >= theta && max_leg_move(&fair_now, &fair_ref) <= fair_quiet && spread_ok {
            fx.venue_shock = Some(VenueShock { fired_at_ms: ts_ms, fair_at_fire: fair_now });
            let (minute, hg, ag) = (fx.match_state.minute(), fx.match_state.home_goals, fx.match_state.away_goals);
            self.revision += 1;
            self.push_tape(TapeEvent {
                fixture_id, timestamp_ms: ts_ms, minute,
                home_goals: hg, away_goals: ag,
                kind: TapeKind::VenueShock,
                detail: format!(
                    "Polymarket repriced first (Δ{:.2} {}) — widened defensively",
                    moves[leg], ["home", "draw", "away"][leg]
                ),
            });
            self.recompute(fixture_id);
        }
    }

    pub fn polymarket(&self, fixture_id: i64) -> Option<&crate::polymarket::PolyPrices> {
        self.fixtures.get(&fixture_id).and_then(|fx| fx.polymarket.as_ref())
    }

    /// Latest TxLINE 1X2 odds for this fixture (home, draw, away decimal).
    pub fn market_odds(&self, fixture_id: i64) -> Option<(f64, f64, f64)> {
        self.fixtures.get(&fixture_id).and_then(|fx| fx.market_odds)
    }

    /// Event timestamp of the last goal — the Polymarket poller bursts its
    /// sampling right after goals, the window markout analysis cares about.
    pub fn last_goal_ms(&self, fixture_id: i64) -> u64 {
        self.fixtures.get(&fixture_id).map(|fx| fx.last_goal_ms).unwrap_or(0)
    }

    /// Settled matches in settlement order — the portfolio's equity curve.
    pub fn settlement_history(&self) -> &[SettledMatch] {
        &self.history
    }

    /// Starting trading capital, the equity curve's origin.
    pub fn starting_capital(&self) -> f64 {
        self.risk_cfg.capital_usdc
    }

    /// The configured worst-case exposure cap, as a fraction of capital.
    pub fn max_exposure_pct(&self) -> f64 {
        self.risk_cfg.max_exposure_pct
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
        self.revision += 1;
        let accepted = !self.positions.would_breach_max_exposure(fill, &self.risk_cfg);
        if accepted {
            self.positions.apply_fill(fill);
        }
        let (minute, h, a) = self.fixtures.get(&fill.fixture_id)
            .map(|fx| (fx.match_state.minute(), fx.match_state.home_goals, fx.match_state.away_goals))
            .unwrap_or((0, 0, 0));
        let side = match fill.direction {
            crate::position::Direction::Long => "hit our ask",
            crate::position::Direction::Short => "lifted our bid",
        };
        self.push_tape(TapeEvent {
            fixture_id: fill.fixture_id,
            timestamp_ms: fill.timestamp_ms,
            minute, home_goals: h, away_goals: a,
            kind: if accepted { TapeKind::Fill } else { TapeKind::FillRejected },
            detail: if accepted {
                format!("taker {side} {:?} · {:.2} USDC @ {:.3}", fill.leg, fill.stake, fill.probability)
            } else {
                format!("REJECTED {:?} {:.2} USDC — exposure cap", fill.leg, fill.stake)
            },
        });
        accepted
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

/// Resolution of the 90-minute markets from the regulation score. 1X2 and
/// O/U 2.5 settle on 90 minutes by industry convention (confirmed live by
/// both TxLINE and Polymarket pricing draw at ~1.0 after a drawn FT) —
/// extra time and shootouts belong to different markets we don't quote.
fn final_outcome(reg_home: u8, reg_away: u8) -> Outcome {
    let result = match reg_home.cmp(&reg_away) {
        std::cmp::Ordering::Greater => Leg::Home,
        std::cmp::Ordering::Less    => Leg::Away,
        std::cmp::Ordering::Equal   => Leg::Draw,
    };
    Outcome { result, over25: reg_home as u32 + reg_away as u32 >= 3 }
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
            venue_shock_theta: 0.08,
            venue_shock_fair_quiet: 0.03,
            venue_shock_mult: 3.0,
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
                regulation_goals: None,
            },
            timestamp_ms: ts,
            official_goals: None,
            regulation_goals: None,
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
    fn test_tape_interleaves_match_events_and_fills() {
        use crate::position::Direction;
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.on_odds(&odds(1, 1000));
        engine.on_score(&score(1, 2000, ScoreAction::Goal, 600));
        engine.try_apply_fill(&Fill {
            fixture_id: 1, leg: Leg::Home, direction: Direction::Long,
            probability: 0.5, stake: 20.0, timestamp_ms: 3000,
        });
        let kinds: Vec<TapeKind> = engine.tape_for(1).iter().map(|e| e.kind).collect();
        assert_eq!(kinds, vec![TapeKind::Goal, TapeKind::Fill]);
        assert!(engine.tape_for(1)[0].detail.contains("GOAL"));

        // Alerts surface goals but not routine accepted fills.
        let alerts = engine.recent_alerts(10);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].kind, TapeKind::Goal);
    }

    #[test]
    fn test_quote_uptime_accrues_only_in_play() {
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        // Pre-match odds (in_running=false): no uptime accrues.
        engine.on_odds(&OddsSnapshot {
            fixture_id: 1, home_odds: 1.8, draw_odds: 3.2, away_odds: 8.0,
            in_running: false, timestamp_ms: 1_000,
        });
        engine.on_odds(&odds(1, 61_000)); // flips in-running; 60s were pre-match
        assert_eq!(engine.quote_uptime(1), (0, 0));

        // Next 30s were in-running and quoted.
        engine.on_score(&score(1, 91_000, ScoreAction::Other("shot".into()), 300));
        let (quoted, inplay) = engine.quote_uptime(1);
        assert_eq!(inplay, 30_000);
        assert_eq!(quoted, 30_000);
    }

    #[test]
    fn test_final_outcome_resolution() {
        // 90-minute markets: the regulation score is the whole story.
        assert_eq!(final_outcome(2, 1).result, Leg::Home);
        assert!(final_outcome(2, 1).over25);
        assert_eq!(final_outcome(0, 0).result, Leg::Draw);
        assert!(!final_outcome(0, 0).over25);
        // Level after 90' — the 1X2 settles as Draw, whatever extra time
        // or the shootout later decide (that's a different market).
        assert_eq!(final_outcome(1, 1).result, Leg::Draw);
        assert!(final_outcome(2, 2).over25, "2-2 in regulation is Over 2.5");
    }

    #[test]
    fn test_shootout_match_settles_as_draw_on_regulation_score() {
        // Australia-Egypt live case: 1-1 after 90', Egypt won the shootout.
        // The 1X2 market resolved Draw the moment regulation ended — both
        // TxLINE and Polymarket priced draw at ~1.0 through extra time.
        use crate::position::Direction;
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.on_odds(&odds(1, 1000));
        assert!(engine.try_apply_fill(&Fill {
            fixture_id: 1, leg: Leg::Draw, direction: Direction::Long,
            probability: 0.25, stake: 20.0, timestamp_ms: 1000,
        }));

        let mut fin = score(1, 9_000_000, ScoreAction::GameFinalised, 7200);
        fin.match_state.home_goals = 1;
        fin.match_state.away_goals = 1;
        fin.home_goals = 1;
        fin.away_goals = 1;
        fin.official_goals = Some((1, 1));
        fin.regulation_goals = Some((1, 1));
        engine.on_score(&fin);

        // Long 20 @ 0.25 on Draw: draw won → +20 × (1/0.25 − 1) = +60.
        assert!((engine.positions().realized_pnl - 60.0).abs() < 1e-9,
            "draw must win at the 90' score, got {}", engine.positions().realized_pnl);
        assert_eq!(engine.settlement_history()[0].result, Leg::Draw);
    }

    #[test]
    fn test_no_quoting_in_extra_time() {
        // The 90-minute markets are determined once regulation ends level —
        // extra time must not produce quotes (nor taker fills).
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.on_odds(&odds(1, 1000));
        assert!(!engine.quote(1).unwrap().skip, "quoting during regulation");

        let mut et = score(1, 2000, ScoreAction::Other("clock_adjustment".into()), 5400);
        et.match_state.phase = MatchPhase::ExtraTime;
        et.match_state.home_goals = 1;
        et.match_state.away_goals = 1;
        engine.on_score(&et);
        assert!(engine.quote(1).unwrap().skip, "no quotes in extra time");
        // Regulation score frozen at the phase transition.
        assert_eq!(engine.match_state(1).unwrap().regulation_goals, Some((1, 1)));
    }

    #[test]
    fn test_var_disallowed_goal_settles_at_official_score() {
        // Live case (Portugal-Croatia): a VAR-disallowed goal stays in the
        // Stats counters, so game_finalised arrives with Stats 2-2 but the
        // official Score.Total of 2-1. The book must settle Home, not Draw,
        // and the displayed score must be the official one.
        use crate::position::Direction;
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.on_odds(&odds(1, 1000));
        assert!(engine.try_apply_fill(&Fill {
            fixture_id: 1, leg: Leg::Home, direction: Direction::Long,
            probability: 0.50, stake: 50.0, timestamp_ms: 1000,
        }));

        let mut fin = score(1, 2000, ScoreAction::GameFinalised, 5700);
        fin.home_goals = 2;
        fin.away_goals = 2;
        fin.match_state.home_goals = 2;
        fin.match_state.away_goals = 2;
        fin.official_goals = Some((2, 1));
        engine.on_score(&fin);

        assert!((engine.positions().realized_pnl - 50.0).abs() < 1e-9,
            "home leg must win at the official 2-1, got {}", engine.positions().realized_pnl);
        let state = engine.match_state(1).unwrap();
        assert_eq!((state.home_goals, state.away_goals), (2, 1));
        assert_eq!(engine.settlement_history()[0].away_goals, 1);
        // The audit still proves the raw feed counters that were anchored.
        assert_eq!(engine.take_pending_verifications()[0].away_goals, 2);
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
            regulation_goals: None,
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

    /// Puts a fixture in-play with a fair value and a PM baseline at `t0`.
    fn seed_for_shock(engine: &mut Engine, t0: u64) -> [f64; 3] {
        engine.on_odds(&odds(1, t0));
        let f = engine.fair_value(1).expect("fair after odds");
        let pm0 = [f.home_win, f.draw, f.away_win];
        engine.on_pm_sample(1, t0, pm0, [None, None, None]);
        pm0
    }

    #[test]
    fn test_venue_shock_fires_and_clears_on_fair_catchup() {
        let t0 = super::VENUE_SHOCK_ACTIVE_FROM_MS + 1_000;
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        let pm0 = seed_for_shock(&mut engine, t0);

        // 31s later PM jumps 0.15 on home while our fair hasn't moved.
        let jumped = [pm0[0] - 0.15, pm0[1] + 0.10, pm0[2] + 0.05];
        engine.on_pm_sample(1, t0 + 31_000, jumped, [None, None, None]);

        let q = engine.quote(1).expect("quote");
        assert_eq!(q.multipliers.venue_shock, 3.0, "shock must widen the spread");
        assert!(engine.tape_for(1).iter().any(|e| matches!(e.kind, TapeKind::VenueShock)),
            "shock must land on the tape");

        // Our fair catches up (odds move sharply) — the shock must clear.
        engine.on_odds(&OddsSnapshot {
            fixture_id: 1, home_odds: 3.60, draw_odds: 3.20, away_odds: 2.20,
            in_running: true, timestamp_ms: t0 + 45_000,
        });
        let q = engine.quote(1).expect("quote");
        assert_eq!(q.multipliers.venue_shock, 1.0, "shock must clear once fair catches up");
    }

    #[test]
    fn test_venue_shock_expires_after_timeout() {
        let t0 = super::VENUE_SHOCK_ACTIVE_FROM_MS + 1_000;
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        let pm0 = seed_for_shock(&mut engine, t0);
        engine.on_pm_sample(1, t0 + 31_000,
            [pm0[0] - 0.15, pm0[1] + 0.10, pm0[2] + 0.05], [None, None, None]);
        assert_eq!(engine.quote(1).unwrap().multipliers.venue_shock, 3.0);

        // Same odds re-arrive (fair unchanged) after the timeout window.
        engine.on_odds(&odds(1, t0 + 31_000 + super::SHOCK_MAX_MS + 1));
        assert_eq!(engine.quote(1).unwrap().multipliers.venue_shock, 1.0,
            "shock must not outlive its timeout even if fair never moves");
    }

    #[test]
    fn test_venue_shock_era_gate_protects_notarized_history() {
        // Identical jump before the activation timestamp must do nothing:
        // pre-activation history was already settled AND notarized on-chain,
        // so a retroactive quote change would fork the published chain.
        let t0 = 1_000_000u64; // long before the gate
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        let pm0 = seed_for_shock(&mut engine, t0);
        engine.on_pm_sample(1, t0 + 31_000,
            [pm0[0] - 0.15, pm0[1] + 0.10, pm0[2] + 0.05], [None, None, None]);

        assert_eq!(engine.quote(1).unwrap().multipliers.venue_shock, 1.0,
            "no shock may fire for events before the activation era");
        assert!(!engine.tape_for(1).iter().any(|e| matches!(e.kind, TapeKind::VenueShock)));
    }

    #[test]
    fn test_venue_shock_ignores_jump_when_fair_moved_too() {
        // If our own fair moved with the venue there's no information
        // asymmetry — the jump must not fire.
        let t0 = super::VENUE_SHOCK_ACTIVE_FROM_MS + 1_000;
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        let pm0 = seed_for_shock(&mut engine, t0);

        // Fair reprices first (odds swing), then PM follows 31s later.
        engine.on_odds(&OddsSnapshot {
            fixture_id: 1, home_odds: 3.60, draw_odds: 3.20, away_odds: 2.20,
            in_running: true, timestamp_ms: t0 + 40_000,
        });
        engine.on_pm_sample(1, t0 + 62_000,
            [pm0[0] - 0.15, pm0[1] + 0.10, pm0[2] + 0.05], [None, None, None]);

        assert_eq!(engine.quote(1).unwrap().multipliers.venue_shock, 1.0,
            "venue catching up to US is not a shock");
    }
}
