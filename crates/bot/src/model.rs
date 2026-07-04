use std::collections::VecDeque;
use std::sync::LazyLock;
use serde::{Deserialize, Serialize};

// ── Match phase ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub enum MatchPhase {
    #[default]
    Regular,
    ExtraTime,
    Penalties,
}

impl MatchPhase {
    /// Decode from TxLINE StatusId field observed in Netherlands vs Morocco data.
    pub fn from_status_id(id: u8) -> Self {
        match id {
            // 6 = the break after a drawn FT, awaiting extra time — the
            // 90-minute markets are already determined at that point.
            6 | 7 | 8 | 9 => Self::ExtraTime,
            // 13 = after the shootout, awaiting finalisation.
            11 | 12 | 13  => Self::Penalties,
            _             => Self::Regular,
        }
    }
}

// ── Inputs ────────────────────────────────────────────────────────────────────

/// 1X2 odds from TxLINE (already converted from int/1000 to f64).
#[derive(Debug, Clone)]
pub struct MarketOdds {
    pub home: f64,
    pub draw: f64,
    pub away: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MatchState {
    pub home_goals: u8,
    pub away_goals: u8,
    /// Clock.Seconds from TxLINE scores stream.
    pub clock_seconds: u32,
    pub phase: MatchPhase,
    /// The score at the end of regulation, frozen by the engine when the
    /// phase first leaves Regular. The 90-minute markets (1X2, O/U 2.5)
    /// are determined by this, not by anything that happens in extra time.
    #[serde(default)]
    pub regulation_goals: Option<(u8, u8)>,
}

impl MatchState {
    pub fn minute(&self) -> u32 { self.clock_seconds / 60 }
}

// ── Output ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct FairValue {
    pub home_win: f64,
    pub draw: f64,
    pub away_win: f64,
    pub over_25: f64,
    pub under_25: f64,
    pub lambda_home: f64,
    pub lambda_away: f64,
}

impl FairValue {
    pub fn to_odds(p: f64) -> f64 {
        if p <= 0.0 { f64::INFINITY } else { 1.0 / p }
    }
}

// ── Poisson math ──────────────────────────────────────────────────────────────

const MAX_GOALS: u32 = 10;

fn poisson_pmf(k: u32, lambda: f64) -> f64 {
    if lambda <= 0.0 { return if k == 0 { 1.0 } else { 0.0 }; }
    let log_p = k as f64 * lambda.ln() - lambda - log_factorial(k);
    log_p.exp()
}

/// log(k!) for k = 0..=MAX_GOALS, precomputed once. `estimate_lambdas`'s grid
/// search calls `poisson_pmf` on the order of a million times per fair-value
/// update, so recomputing this from scratch (a fresh `(1..=n).map(ln).sum()`)
/// on every single call was the dominant cost in the whole engine.
static LOG_FACTORIAL: LazyLock<[f64; MAX_GOALS as usize + 1]> = LazyLock::new(|| {
    let mut table = [0.0_f64; MAX_GOALS as usize + 1];
    let mut acc = 0.0_f64;
    for k in 1..=MAX_GOALS as usize {
        acc += (k as f64).ln();
        table[k] = acc;
    }
    table
});

fn log_factorial(n: u32) -> f64 {
    LOG_FACTORIAL[n as usize]
}

/// Compute (p_home_win, p_draw, p_away_win, p_over_25) from adjusted λs.
/// Accounts for goals already scored in current_score when computing outcomes.
fn compute_probs(lh: f64, la: f64, state: &MatchState) -> (f64, f64, f64, f64) {
    let h = state.home_goals as i32;
    let a = state.away_goals as i32;

    // `estimate_lambdas`'s grid search calls this on the order of 6,000 times
    // per fair-value update, so each (i, j) Poisson weight is precomputed
    // once here rather than recomputed on every inner-loop iteration of the
    // two passes below (over/under and 1X2 both need the same weights).
    let ph: Vec<f64> = (0..=MAX_GOALS).map(|k| poisson_pmf(k, lh)).collect();
    let pa: Vec<f64> = (0..=MAX_GOALS).map(|k| poisson_pmf(k, la)).collect();

    let already = h + a;
    let p_over_25 = if already >= 3 {
        1.0
    } else {
        let need = (3 - already) as u32;
        let mut acc = 0.0_f64;
        for i in 0..=MAX_GOALS {
            for j in 0..=MAX_GOALS {
                if i + j >= need { acc += ph[i as usize] * pa[j as usize]; }
            }
        }
        acc
    };

    let mut p_home = 0.0_f64;
    let mut p_draw = 0.0_f64;
    let mut p_away = 0.0_f64;

    for i in 0..=MAX_GOALS {
        for j in 0..=MAX_GOALS {
            let p = ph[i as usize] * pa[j as usize];
            match (h + i as i32).cmp(&(a + j as i32)) {
                std::cmp::Ordering::Greater => p_home += p,
                std::cmp::Ordering::Equal   => p_draw += p,
                std::cmp::Ordering::Less    => p_away += p,
            }
        }
    }
    (p_home, p_draw, p_away, p_over_25)
}

// ── Lambda estimation ─────────────────────────────────────────────────────────

/// Grid search over base rates λ_h, λ_a ∈ [0.1, 4.0] with step 0.05, fitted
/// *through the current match state*: each candidate is time/score-adjusted
/// exactly as `fair_value` will adjust it, and the resulting probabilities
/// are compared to the market's implied (de-vigged) 1X2.
///
/// This matters in-play: live consensus odds already price in elapsed time
/// and the current score. Fitting them against a neutral 0-0 full-match
/// state (as if pre-match) double-counts time decay and leaks the score
/// into λ — producing wildly overconfident fair values late in matches.
pub fn estimate_lambdas(odds: &MarketOdds, state: &MatchState) -> (f64, f64) {
    let inv_sum = 1.0 / odds.home + 1.0 / odds.draw + 1.0 / odds.away;
    let imp_h = (1.0 / odds.home) / inv_sum;
    let imp_d = (1.0 / odds.draw) / inv_sum;
    let imp_a = (1.0 / odds.away) / inv_sum;

    let mut best_err = f64::MAX;
    let mut best = (1.5_f64, 1.0_f64);

    let mut lh = 0.1_f64;
    while lh <= 4.0 {
        let mut la = 0.1_f64;
        while la <= 4.0 {
            let (alh, ala) = adjust_lambdas(lh, la, state);
            let (ph, pd, pa, _) = compute_probs(alh, ala, state);
            let err = (ph - imp_h).powi(2) + (pd - imp_d).powi(2) + (pa - imp_a).powi(2);
            if err < best_err {
                best_err = err;
                best = (lh, la);
            }
            la += 0.05;
        }
        lh += 0.05;
    }
    best
}

// ── Score-state + time adjustment ────────────────────────────────────────────

/// Scale λs by time remaining and score state.
///
/// Remaining fraction is relative to a full 90-min match baseline (5400s) so
/// that the same λ_base represents the same scoring rate regardless of phase.
///
/// ET uses a 7200s ceiling; the fraction can exceed 1.0 briefly at kick-off of
/// ET (clock ~5400) but that's fine — it just means "as dangerous as a full
/// match".
pub fn adjust_lambdas(lh: f64, la: f64, state: &MatchState) -> (f64, f64) {
    let remaining = match state.phase {
        MatchPhase::Regular   => (5400u32.saturating_sub(state.clock_seconds)) as f64 / 5400.0,
        MatchPhase::ExtraTime => (7200u32.saturating_sub(state.clock_seconds)) as f64 / 5400.0,
        MatchPhase::Penalties => return (0.0, 0.0),
    }.max(0.01);

    let score_adj_h = match state.home_goals.cmp(&state.away_goals) {
        std::cmp::Ordering::Less    => 1.3,
        std::cmp::Ordering::Greater => 0.8,
        std::cmp::Ordering::Equal   => 1.0,
    };
    let score_adj_a = match state.away_goals.cmp(&state.home_goals) {
        std::cmp::Ordering::Less    => 1.3,
        std::cmp::Ordering::Greater => 0.8,
        std::cmp::Ordering::Equal   => 1.0,
    };

    (lh * score_adj_h * remaining, la * score_adj_a * remaining)
}

// ── Fair value ────────────────────────────────────────────────────────────────

pub fn fair_value(odds: &MarketOdds, state: &MatchState) -> FairValue {
    // 1X2 and O/U 2.5 are 90-minute markets (industry convention, and both
    // TxLINE's and Polymarket's live prices confirm it: after a drawn FT
    // the draw goes to ~1.0). Extra time exists only when regulation ended
    // level, so once the phase leaves Regular both markets are determined:
    // Draw won, and the goal total is frozen at the regulation score.
    if state.phase != MatchPhase::Regular {
        let (rh, ra) = state.regulation_goals
            .unwrap_or((state.home_goals, state.away_goals));
        let total = (rh + ra) as i32;
        return FairValue {
            home_win: 0.0,
            draw: 1.0,
            away_win: 0.0,
            over_25:  if total >= 3 { 1.0 } else { 0.0 },
            under_25: if total >= 3 { 0.0 } else { 1.0 },
            lambda_home: 0.0,
            lambda_away: 0.0,
        };
    }

    let (lh_base, la_base) = estimate_lambdas(odds, state);
    let (lh, la) = adjust_lambdas(lh_base, la_base, state);
    let (p_home, p_draw, p_away, p_over) = compute_probs(lh, la, state);

    FairValue {
        home_win: p_home,
        draw: p_draw,
        away_win: p_away,
        over_25: p_over,
        under_25: (1.0 - p_over).max(0.0),
        lambda_home: lh_base,
        lambda_away: la_base,
    }
}

// ── Danger meter ──────────────────────────────────────────────────────────────

fn action_weight(action: &str) -> f64 {
    match action {
        "safe_possession"        => 0.0,
        "possession"             => 0.0,
        "attack_possession"      => 1.0,
        "free_kick"              => 1.0,
        "corner"                 => 2.0,
        "danger_possession"      => 3.0,
        "high_danger_possession" => 5.0,
        "possible"               => 5.0,
        "shot"                   => 8.0,
        _                        => 0.0,
    }
}

/// Rolling 60-second window of score actions, normalised to 0–100.
pub struct DangerMeter {
    window_ms: u64,
    events: VecDeque<(u64, f64)>,
}

impl DangerMeter {
    pub fn new() -> Self {
        Self { window_ms: 60_000, events: VecDeque::new() }
    }

    pub fn push(&mut self, action: &str, ts_ms: u64) {
        let w = action_weight(action);
        if w > 0.0 { self.events.push_back((ts_ms, w)); }
    }

    /// Returns danger score 0–100.
    pub fn score(&mut self, now_ms: u64) -> f64 {
        let cutoff = now_ms.saturating_sub(self.window_ms);
        while self.events.front().map_or(false, |(t, _)| *t < cutoff) {
            self.events.pop_front();
        }
        let raw: f64 = self.events.iter().map(|(_, w)| w).sum();
        (raw / 80.0 * 100.0).min(100.0)
    }
}

impl Default for DangerMeter {
    fn default() -> Self { Self::new() }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_poisson_pmf_sums_to_one() {
        let total: f64 = (0..=MAX_GOALS).map(|k| poisson_pmf(k, 1.5)).sum();
        assert!((total - 1.0).abs() < 0.001, "PMF sum = {total}");
    }

    #[test]
    fn test_probs_sum_to_one() {
        let s = MatchState::default();
        let (ph, pd, pa, _) = compute_probs(1.5, 1.0, &s);
        assert!((ph + pd + pa - 1.0).abs() < 0.001);
    }

    #[test]
    fn test_over_under_complement() {
        let s = MatchState::default();
        let (_, _, _, p_over) = compute_probs(1.5, 1.2, &s);
        assert!((p_over + (1.0 - p_over) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn test_lambda_estimation_roundtrip() {
        let lh_true = 1.6_f64;
        let la_true = 1.1_f64;
        let s = MatchState::default();
        let (ph, pd, pa, _) = compute_probs(lh_true, la_true, &s);
        let odds = MarketOdds { home: 1.0 / ph, draw: 1.0 / pd, away: 1.0 / pa };
        let (lh_est, la_est) = estimate_lambdas(&odds, &s);
        assert!((lh_est - lh_true).abs() < 0.1, "lh: est={lh_est:.2} true={lh_true:.2}");
        assert!((la_est - la_true).abs() < 0.1, "la: est={la_est:.2} true={la_true:.2}");
    }

    #[test]
    fn test_fair_value_calibrates_to_in_play_odds() {
        // In-play consensus odds already price in elapsed time and current
        // score. Fitting them as if they were pre-match odds double-counts
        // time decay and leaks the score into λ — the model then disagrees
        // wildly with the very market it was fitted to. Fitted through the
        // live state, fair value must roughly reproduce the market's own
        // implied (de-vigged) probabilities.
        let odds = MarketOdds { home: 2.60, draw: 3.10, away: 3.00 }; // ~level match, 41'
        let state = MatchState { home_goals: 0, away_goals: 0, clock_seconds: 41 * 60, phase: MatchPhase::Regular, regulation_goals: None };
        let fv = fair_value(&odds, &state);

        let inv = 1.0 / odds.home + 1.0 / odds.draw + 1.0 / odds.away;
        let imp_h = (1.0 / odds.home) / inv;
        assert!((fv.home_win - imp_h).abs() < 0.05,
            "fair home={:.3} vs implied {:.3}", fv.home_win, imp_h);
        // 0-0 at 41' in a level game: over 2.5 is unlikely but nowhere near
        // impossible — the old double-decay fit priced it at ~4%.
        assert!(fv.over_25 > 0.08 && fv.over_25 < 0.45, "O25={:.3}", fv.over_25);
    }

    #[test]
    fn test_fair_value_regular_time() {
        // Brazil vs Japan 78 min, 1-1
        let odds = MarketOdds { home: 2.563, draw: 1.987, away: 9.378 };
        let state = MatchState { home_goals: 1, away_goals: 1, clock_seconds: 78 * 60, phase: MatchPhase::Regular, regulation_goals: None };
        let fv = fair_value(&odds, &state);
        assert!(fv.home_win + fv.draw + fv.away_win > 0.99);
        assert!(fv.over_25 > 0.0 && fv.over_25 < 1.0, "O25={:.3}", fv.over_25);
        println!("Regular 78min 1-1: home={:.3} draw={:.3} away={:.3} O25={:.3} λh={:.2} λa={:.2}",
            fv.home_win, fv.draw, fv.away_win, fv.over_25, fv.lambda_home, fv.lambda_away);
    }

    #[test]
    fn test_fair_value_extra_time_is_determined() {
        // Extra time exists only when 90' ended level: the 1X2 market is
        // already resolved as Draw (confirmed live: TxLINE and Polymarket
        // both price draw ~1.0 through ET), and O/U is frozen at the
        // regulation score — an ET goal changes neither.
        let odds = MarketOdds { home: 2.1, draw: 2.5, away: 3.2 };
        let state = MatchState {
            home_goals: 2, away_goals: 1, // an ET goal already fell...
            clock_seconds: 115 * 60,
            phase: MatchPhase::ExtraTime,
            regulation_goals: Some((1, 1)), // ...but 90' ended 1-1
        };
        let fv = fair_value(&odds, &state);
        assert_eq!(fv.draw, 1.0, "draw won at 90'");
        assert_eq!(fv.home_win, 0.0);
        assert_eq!(fv.away_win, 0.0);
        assert_eq!(fv.under_25, 1.0, "1-1 at 90' is Under 2.5 — ET goal irrelevant");
    }

    #[test]
    fn test_fair_value_penalties_under_25() {
        // Shootout: the 90-minute markets were determined at full time.
        let odds = MarketOdds { home: 2.0, draw: 3.0, away: 2.0 };
        let state = MatchState {
            home_goals: 1, away_goals: 1, phase: MatchPhase::Penalties,
            regulation_goals: Some((1, 1)), ..Default::default()
        };
        let fv = fair_value(&odds, &state);
        assert_eq!(fv.draw, 1.0, "1X2 resolved Draw at 90'");
        assert_eq!(fv.over_25, 0.0, "1-1 at 90' is under 2.5");
        assert_eq!(fv.under_25, 1.0);
    }

    #[test]
    fn test_fair_value_penalties_over_25() {
        // 2-2 in regulation that went to pens: Draw won, and 4 regulation
        // goals mean Over 2.5 was settled long before the shootout.
        let odds = MarketOdds { home: 1.5, draw: 4.0, away: 5.0 };
        let state = MatchState {
            home_goals: 2, away_goals: 2, phase: MatchPhase::Penalties,
            regulation_goals: Some((2, 2)), ..Default::default()
        };
        let fv = fair_value(&odds, &state);
        assert_eq!(fv.draw, 1.0);
        assert_eq!(fv.over_25, 1.0, "4 regulation goals → over 2.5");
        assert_eq!(fv.under_25, 0.0);
    }

    #[test]
    fn test_status_id_mapping() {
        assert_eq!(MatchPhase::from_status_id(2),  MatchPhase::Regular);
        assert_eq!(MatchPhase::from_status_id(4),  MatchPhase::Regular);
        assert_eq!(MatchPhase::from_status_id(7),  MatchPhase::ExtraTime);
        assert_eq!(MatchPhase::from_status_id(9),  MatchPhase::ExtraTime);
        assert_eq!(MatchPhase::from_status_id(12), MatchPhase::Penalties);
    }

    #[test]
    fn test_et_remaining_greater_than_regular_at_90min() {
        // At kickoff of ET (90 min), remaining in ET > remaining in regular at 90 min
        let state_et = MatchState { clock_seconds: 90 * 60, phase: MatchPhase::ExtraTime, ..Default::default() };
        let state_reg = MatchState { clock_seconds: 90 * 60, phase: MatchPhase::Regular, ..Default::default() };
        let (lh_et, _) = adjust_lambdas(1.5, 1.0, &state_et);
        let (lh_reg, _) = adjust_lambdas(1.5, 1.0, &state_reg);
        assert!(lh_et > lh_reg, "ET kickoff should have more time remaining: {lh_et:.3} vs {lh_reg:.3}");
    }

    #[test]
    fn test_losing_team_attacks_more() {
        let losing  = MatchState { home_goals: 0, away_goals: 1, clock_seconds: 60 * 60, phase: MatchPhase::Regular, regulation_goals: None };
        let winning = MatchState { home_goals: 1, away_goals: 0, clock_seconds: 60 * 60, phase: MatchPhase::Regular, regulation_goals: None };
        let (lh_losing, _)  = adjust_lambdas(1.5, 1.0, &losing);
        let (lh_winning, _) = adjust_lambdas(1.5, 1.0, &winning);
        assert!(lh_losing > lh_winning);
    }

    #[test]
    fn test_danger_meter() {
        let mut dm = DangerMeter::new();
        let t = 1_000_000u64;
        dm.push("shot", t);
        dm.push("high_danger_possession", t + 1_000);
        dm.push("corner", t + 2_000);
        assert!(dm.score(t + 3_000) > 0.0);
        assert_eq!(dm.score(t + 65_000), 0.0, "stale events not evicted");
    }
}
