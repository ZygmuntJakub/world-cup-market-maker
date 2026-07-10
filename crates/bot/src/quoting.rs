use crate::{
    config::QuotingConfig,
    model::{FairValue, MatchPhase, MatchState},
};

// ── Types ─────────────────────────────────────────────────────────────────────

/// Bid/ask quote for a single probability leg (e.g. home win).
#[derive(Debug, Clone)]
pub struct LegQuote {
    /// Our fair probability estimate.
    pub fair_prob: f64,
    /// Probability mid-point after divergence skew.
    pub mid_prob: f64,
    /// We buy at this probability (= sell at bid_odds to counterparty).
    pub bid_prob: f64,
    /// We sell at this probability (= buy at ask_odds from counterparty).
    pub ask_prob: f64,
    /// Decimal odds for our bid (counterparty's lay).
    pub bid_odds: f64,
    /// Decimal odds for our ask (counterparty's back).
    pub ask_odds: f64,
}

impl LegQuote {
    fn build(fair_prob: f64, mid_prob: f64, half_spread: f64) -> Self {
        let bid_prob = (mid_prob - half_spread).max(0.01);
        let ask_prob = (mid_prob + half_spread).min(0.99);
        Self {
            fair_prob,
            mid_prob,
            bid_prob,
            ask_prob,
            bid_odds: 1.0 / bid_prob,  // we back at above-fair odds
            ask_odds: 1.0 / ask_prob,  // we lay at below-fair odds
        }
    }
}

/// Breakdown of spread multipliers — useful for dashboard and diagnostics.
#[derive(Debug, Clone)]
pub struct SpreadMultipliers {
    pub entropy:     f64,
    pub danger:      f64,
    pub phase:       f64,
    pub divergence:  f64,
    /// Polymarket moved sharply while our fair sat still — the venue saw
    /// something our pipeline hasn't yet (see `Engine::on_pm_sample`).
    pub venue_shock: f64,
    pub total:       f64,
}

/// Full quote for all markets on one fixture.
#[derive(Debug, Clone)]
pub struct MarketQuote {
    pub home:     LegQuote,
    pub draw:     LegQuote,
    pub away:     LegQuote,
    pub over_25:  LegQuote,
    pub under_25: LegQuote,
    pub half_spread:  f64,
    pub multipliers:  SpreadMultipliers,
    /// True when we deliberately refuse to quote (penalties, blackout, etc.)
    pub skip: bool,
}

impl MarketQuote {
    fn skipped() -> Self {
        let zero = LegQuote { fair_prob: 0.0, mid_prob: 0.0, bid_prob: 0.0,
            ask_prob: 0.0, bid_odds: 0.0, ask_odds: 0.0 };
        let mults = SpreadMultipliers { entropy: 1.0, danger: 1.0, phase: 1.0,
            divergence: 1.0, venue_shock: 1.0, total: 1.0 };
        Self { home: zero.clone(), draw: zero.clone(), away: zero.clone(),
               over_25: zero.clone(), under_25: zero, half_spread: 0.0,
               multipliers: mults, skip: true }
    }
}

/// Inputs to the quoting engine beyond fair value and config.
pub struct QuoteContext<'a> {
    pub fair:          &'a FairValue,
    /// Current 1X2 market odds from TxLINE (used to detect divergence).
    pub market_home:   f64,
    pub market_draw:   f64,
    pub market_away:   f64,
    /// 0–100 from DangerMeter.
    pub danger_score:  f64,
    pub state:         &'a MatchState,
    /// Milliseconds since last goal event; 0 if no goal yet this session.
    pub ms_since_goal: u64,
    /// TxLINE's own `InRunning` flag. This is an *in-play* market maker — it
    /// must not quote (or let the taker trade) on pre-match odds, and must
    /// stop again if the flag drops mid-match (e.g. half-time break).
    pub in_running:    bool,
    /// 1.0 normally; the configured shock multiplier while a venue shock is
    /// active. Computed by the engine (it owns the PM/fair history).
    pub venue_shock:   f64,
    /// Whether the extreme-probability quote band applies (era-gated by the
    /// engine — see `QUOTE_BAND_ACTIVE_FROM_MS`).
    pub band_active:   bool,
}

/// No market is offered on a leg whose fair probability sits outside this
/// band. Beyond it the payout asymmetry (20×+) turns the book into a
/// lottery-ticket collector: the risk gate naturally accepts capped-loss
/// longs on long-shot legs and rejects the shorts, so random flow feeds us
/// miracle bets — two stoppage-time comebacks dominated the whole restated
/// equity curve. An MM's income should be the spread, not the tails.
const QUOTE_BAND: (f64, f64) = (0.05, 0.95);

// ── Public API ────────────────────────────────────────────────────────────────

pub fn compute_quote(ctx: &QuoteContext, cfg: &QuotingConfig) -> MarketQuote {
    // Only quote while the match is actually live — never pre-match, and
    // not during any break where TxLINE reports InRunning=false.
    if !ctx.in_running {
        return MarketQuote::skipped();
    }
    // The 90-minute markets are determined the moment regulation ends in a
    // draw (extra time exists only then): 1X2 resolved as Draw, O/U frozen
    // at the regulation score. Quoting a determined market is nonsense —
    // stand down for extra time and the shootout, exactly like the venues.
    if ctx.state.phase != MatchPhase::Regular {
        return MarketQuote::skipped();
    }

    let mults = compute_multipliers(ctx, cfg);
    let half_spread = (cfg.base_spread / 2.0 * mults.total).min(0.15);

    // Center all quotes on our fair value: bid < fair < ask.
    // The divergence multiplier already widens spread when we differ from market.
    let leg = |fair: f64| {
        if ctx.band_active && !(QUOTE_BAND.0..=QUOTE_BAND.1).contains(&fair) {
            // No market on this leg — the zeroed quote is the "not offered"
            // sentinel the taker (and dashboard) already understand.
            LegQuote { fair_prob: fair, mid_prob: 0.0, bid_prob: 0.0,
                       ask_prob: 0.0, bid_odds: 0.0, ask_odds: 0.0 }
        } else {
            LegQuote::build(fair, fair, half_spread)
        }
    };
    MarketQuote {
        home:     leg(ctx.fair.home_win),
        draw:     leg(ctx.fair.draw),
        away:     leg(ctx.fair.away_win),
        over_25:  leg(ctx.fair.over_25),
        under_25: leg(ctx.fair.under_25),
        half_spread,
        multipliers: mults,
        skip: false,
    }
}

// ── Multipliers ───────────────────────────────────────────────────────────────

fn compute_multipliers(ctx: &QuoteContext, cfg: &QuotingConfig) -> SpreadMultipliers {
    let entropy     = entropy_mult(ctx.fair);
    let danger      = danger_mult(ctx.danger_score);
    let phase       = phase_mult(ctx.state, ctx.ms_since_goal, cfg);
    let divergence  = divergence_mult(ctx, cfg);
    let venue_shock = ctx.venue_shock;
    let total       = entropy * danger * phase * divergence * venue_shock;
    SpreadMultipliers { entropy, danger, phase, divergence, venue_shock, total }
}

/// Shannon entropy of 1X2 distribution normalised to [1.0, 1.5].
/// Low entropy (dominant outcome) → 1.0. Maximum uncertainty → 1.5.
fn entropy_mult(fv: &FairValue) -> f64 {
    let h = |p: f64| if p > 0.0 { -p * p.ln() } else { 0.0 };
    let entropy = h(fv.home_win) + h(fv.draw) + h(fv.away_win);
    let max_entropy = (3.0_f64).ln(); // ln(3) ≈ 1.099
    1.0 + (entropy / max_entropy) * 0.5
}

/// High danger score → wider spread (goal likely → imminent repricing).
fn danger_mult(danger_score: f64) -> f64 {
    1.0 + (danger_score / 100.0) * 2.0
}

/// Wider spread post-goal, in ET, and in endgame (last ~5 min).
fn phase_mult(state: &MatchState, ms_since_goal: u64, cfg: &QuotingConfig) -> f64 {
    let mut mult = match state.phase {
        MatchPhase::ExtraTime => 1.5,
        _                     => 1.0,
    };

    let min = state.minute();
    let is_endgame = matches!(state.phase, MatchPhase::Regular if min >= 85)
                  || matches!(state.phase, MatchPhase::ExtraTime if min >= 115);
    if is_endgame {
        mult *= cfg.endgame_mult;
    }

    // Post-goal blackout: widen heavily for 120s after a goal.
    if ms_since_goal < 120_000 && ms_since_goal > 0 {
        mult = mult.max(cfg.post_goal_mult);
    }

    mult
}

/// When our model diverges from market, widen spread proportionally.
fn divergence_mult(ctx: &QuoteContext, cfg: &QuotingConfig) -> f64 {
    let inv_sum = 1.0 / ctx.market_home + 1.0 / ctx.market_draw + 1.0 / ctx.market_away;
    let imp_h = (1.0 / ctx.market_home) / inv_sum;
    let imp_a = (1.0 / ctx.market_away) / inv_sum;

    // Use max absolute divergence across home/away (draw is determined by the other two)
    let div = (ctx.fair.home_win - imp_h).abs().max((ctx.fair.away_win - imp_a).abs());
    if div < cfg.divergence_threshold {
        1.0
    } else {
        let factor = ((div - cfg.divergence_threshold) / cfg.divergence_threshold).min(2.0);
        1.0 + factor * (cfg.divergence_mult - 1.0)
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FairValue, MatchPhase, MatchState};

    fn test_cfg() -> QuotingConfig {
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

    fn fair_60_30_10() -> FairValue {
        FairValue { home_win: 0.60, draw: 0.30, away_win: 0.10,
                    over_25: 0.55, under_25: 0.45, lambda_home: 1.5, lambda_away: 0.8 }
    }

    fn state_regular_60() -> MatchState {
        MatchState { home_goals: 0, away_goals: 0, clock_seconds: 60 * 60, phase: MatchPhase::Regular, regulation_goals: None }
    }

    #[test]
    fn test_bid_below_fair_ask_above_fair() {
        let fv = fair_60_30_10();
        let state = state_regular_60();
        let ctx = QuoteContext { fair: &fv, market_home: 1.80, market_draw: 3.20,
            market_away: 8.00, danger_score: 0.0, state: &state, ms_since_goal: 0, in_running: true, venue_shock: 1.0, band_active: false };
        let q = compute_quote(&ctx, &test_cfg());
        assert!(!q.skip);
        assert!(q.home.bid_prob  < fv.home_win, "bid should be below fair");
        assert!(q.home.ask_prob  > fv.home_win, "ask should be above fair");
        assert!(q.home.bid_odds  > 1.0 / fv.home_win, "bid in odds space");
        assert!(q.home.ask_odds  < 1.0 / fv.home_win, "ask in odds space");
    }

    #[test]
    fn test_danger_widens_spread() {
        let fv = fair_60_30_10();
        let state = state_regular_60();
        let ctx_calm = QuoteContext { fair: &fv, market_home: 1.80, market_draw: 3.20,
            market_away: 8.00, danger_score: 0.0, state: &state, ms_since_goal: 0, in_running: true, venue_shock: 1.0, band_active: false };
        let ctx_hot  = QuoteContext { danger_score: 80.0, ..ctx_calm };
        let q_calm = compute_quote(&ctx_calm, &test_cfg());
        let q_hot  = compute_quote(&ctx_hot,  &test_cfg());
        assert!(q_hot.half_spread > q_calm.half_spread,
            "hot={:.4} calm={:.4}", q_hot.half_spread, q_calm.half_spread);
    }

    #[test]
    fn test_post_goal_widens_spread() {
        let fv = fair_60_30_10();
        let state = state_regular_60();
        let ctx_base      = QuoteContext { fair: &fv, market_home: 1.80, market_draw: 3.20,
            market_away: 8.00, danger_score: 0.0, state: &state, ms_since_goal: 0, in_running: true, venue_shock: 1.0, band_active: false };
        let ctx_post_goal = QuoteContext { ms_since_goal: 30_000, ..ctx_base }; // 30s after goal
        let q_base      = compute_quote(&ctx_base,      &test_cfg());
        let q_post_goal = compute_quote(&ctx_post_goal, &test_cfg());
        assert!(q_post_goal.half_spread > q_base.half_spread);
        assert!(q_post_goal.multipliers.phase >= test_cfg().post_goal_mult);
    }

    #[test]
    fn test_endgame_widens_spread() {
        let fv = fair_60_30_10();
        let cfg = test_cfg();
        let state_normal  = MatchState { clock_seconds: 60 * 60, phase: MatchPhase::Regular, ..Default::default() };
        let state_endgame = MatchState { clock_seconds: 87 * 60, phase: MatchPhase::Regular, ..Default::default() };
        let q_normal  = compute_quote(&QuoteContext { fair: &fv, market_home: 1.80,
            market_draw: 3.20, market_away: 8.00, danger_score: 0.0,
            state: &state_normal, ms_since_goal: 0, in_running: true, venue_shock: 1.0, band_active: false }, &cfg);
        let q_endgame = compute_quote(&QuoteContext { fair: &fv, market_home: 1.80,
            market_draw: 3.20, market_away: 8.00, danger_score: 0.0,
            state: &state_endgame, ms_since_goal: 0, in_running: true, venue_shock: 1.0, band_active: false }, &cfg);
        assert!(q_endgame.half_spread > q_normal.half_spread);
    }

    #[test]
    fn test_penalties_returns_skip() {
        let fv = fair_60_30_10();
        let state = MatchState { phase: MatchPhase::Penalties, ..Default::default() };
        let ctx = QuoteContext { fair: &fv, market_home: 2.0, market_draw: 3.0,
            market_away: 2.0, danger_score: 0.0, state: &state, ms_since_goal: 0, in_running: true, venue_shock: 1.0, band_active: false };
        let q = compute_quote(&ctx, &test_cfg());
        assert!(q.skip, "should not quote during penalties");
    }

    #[test]
    fn test_divergence_widens_spread() {
        let fv = fair_60_30_10(); // fair: home=0.60
        let state = state_regular_60();
        // Market implies home ~0.45 → divergence 0.15 > threshold 0.05
        let ctx = QuoteContext { fair: &fv, market_home: 2.20, market_draw: 3.20,
            market_away: 8.00, danger_score: 0.0, state: &state, ms_since_goal: 0, in_running: true, venue_shock: 1.0, band_active: false };
        let ctx_aligned = QuoteContext { market_home: 1.67, ..ctx }; // ~0.60 implied
        let q_div     = compute_quote(&ctx,         &test_cfg());
        let q_aligned = compute_quote(&ctx_aligned, &test_cfg());
        assert!(q_div.multipliers.divergence > 1.0, "should trigger divergence mult");
        assert!(q_div.half_spread > q_aligned.half_spread);
    }

    #[test]
    fn test_band_withdraws_extreme_legs_but_only_when_active() {
        // Away fair = 0.02 (odds 50×): with the band active that leg gets
        // no market, while mid-band legs quote normally. With the band
        // inactive (pre-activation history) everything quotes as before.
        let fv = FairValue { home_win: 0.68, draw: 0.30, away_win: 0.02,
                             over_25: 0.55, under_25: 0.45, lambda_home: 1.5, lambda_away: 0.4 };
        let state = state_regular_60();
        let ctx = QuoteContext { fair: &fv, market_home: 1.45, market_draw: 3.40,
            market_away: 40.0, danger_score: 0.0, state: &state, ms_since_goal: 0,
            in_running: true, venue_shock: 1.0, band_active: true };
        let q = compute_quote(&ctx, &test_cfg());
        assert!(q.away.bid_prob == 0.0 && q.away.ask_prob == 0.0,
            "2% leg must not be offered while the band is active");
        assert!(q.home.bid_prob > 0.0, "mid-band legs must quote normally");

        let ctx_legacy = QuoteContext { band_active: false, ..ctx };
        let q = compute_quote(&ctx_legacy, &test_cfg());
        assert!(q.away.bid_prob > 0.0,
            "pre-activation history must keep quoting extremes (era gate)");
    }

    #[test]
    fn test_no_quotes_outside_regulation() {
        // The 90-minute markets are determined once regulation ends level —
        // extra time and the shootout must produce no quotes at all.
        let fv = fair_60_30_10();
        let cfg = test_cfg();
        let state_et  = MatchState { clock_seconds: 95 * 60, phase: MatchPhase::ExtraTime, ..Default::default() };
        let q_et = compute_quote(&QuoteContext { fair: &fv, market_home: 1.80,
            market_draw: 3.20, market_away: 8.00, danger_score: 0.0,
            state: &state_et, ms_since_goal: 0, in_running: true, venue_shock: 1.0, band_active: false }, &cfg);
        assert!(q_et.skip, "no quoting in extra time — 1X2/OU already resolved");
    }
}
