use std::collections::HashMap;
use crate::{config::RiskConfig, model::FairValue};

// ── Types ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Leg { Home, Draw, Away, Over25, Under25 }

/// Final resolution of a fixture across both quoted markets: exactly one
/// 1X2 leg wins and exactly one of Over/Under 2.5 wins.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Outcome {
    /// The winning 1X2 leg (`Home`, `Draw`, or `Away`).
    pub result: Leg,
    pub over25: bool,
}

/// Direction of a fill from our perspective as market maker.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Direction {
    /// We backed this outcome (long probability, win if outcome happens).
    Long,
    /// We layed this outcome (short probability, win if outcome doesn't happen).
    Short,
}

/// A single matched trade.
#[derive(Debug, Clone)]
pub struct Fill {
    pub fixture_id: i64,
    pub leg:        Leg,
    pub direction:  Direction,
    /// Probability at which we traded (= 1 / decimal_odds).
    pub probability: f64,
    /// Stake in USDC (always positive).
    pub stake:      f64,
    pub timestamp_ms: u64,
}

/// Aggregated state for one leg of one fixture.
///
/// P&L is accumulated **per fill at the fill's own price** into the two
/// possible resolutions (`pnl_win`/`pnl_lose`). It must never be recomputed
/// from a direction-pooled average price: an MM's longs execute at the bid
/// and shorts at the ask, and pooling them into one VWAP settles matched
/// flow to zero — silently destroying exactly the spread income the whole
/// strategy exists to earn. (Found live 2026-07-10: 22 matches of "random
/// flow somehow beats us" traced to this; a locked-in back-at-0.48 /
/// lay-at-0.52 pair settled to 0.00 instead of +1.60 per 10 staked.)
#[derive(Debug, Clone, Default)]
pub struct LegBook {
    /// Positive = net long stake, negative = net short stake, in USDC.
    pub net_stake:   f64,
    /// Volume-weighted average probability across all fills on this leg —
    /// display/diagnostics only, never an input to P&L.
    pub avg_prob:    f64,
    /// Cumulative volume (sum of all fill stakes) for VWAP denominator.
    volume:          f64,
    /// P&L if this outcome happens: Σ Long +S·(1/p − 1), Short −S·(1/p − 1).
    pnl_win:         f64,
    /// P&L if this outcome doesn't happen: Σ Long −S, Short +S.
    pnl_lose:        f64,
    /// Settled P&L once the match result is known.
    pub realized_pnl: f64,
    pub settled:     bool,
    /// Number of fills applied to this leg — the "how many trades" a user
    /// asking about position activity actually wants to see, since
    /// `net_stake` alone hides how much two-sided flow netted out.
    pub fill_count:  u32,
}

impl LegBook {
    pub fn apply(&mut self, direction: Direction, probability: f64, stake: f64) {
        let signed = match direction {
            Direction::Long  =>  stake,
            Direction::Short => -stake,
        };
        // Update VWAP: weight by absolute stake, direction-independent
        let new_vol = self.volume + stake;
        self.avg_prob = if new_vol > 0.0 {
            (self.avg_prob * self.volume + probability * stake) / new_vol
        } else {
            probability
        };
        self.volume   = new_vol;
        self.net_stake += signed;
        if probability > 0.0 {
            self.pnl_win += signed * (1.0 / probability - 1.0);
        }
        self.pnl_lose -= signed;
        self.fill_count += 1;
    }

    /// Unrealized P&L: the expected settlement value under `fair_prob`.
    pub fn unrealized_pnl(&self, fair_prob: f64) -> f64 {
        if self.settled || self.volume == 0.0 { return 0.0; }
        fair_prob * self.pnl_win + (1.0 - fair_prob) * self.pnl_lose
    }

    /// Settle this leg. `won` = true if this outcome actually happened.
    /// Returns the newly realized P&L — 0.0 on repeat calls, so callers can
    /// accumulate the return value without double-counting a duplicate
    /// `game_finalised` event.
    pub fn settle(&mut self, won: bool) -> f64 {
        if self.settled { return 0.0; }
        self.settled = true;
        self.realized_pnl = if won { self.pnl_win } else { self.pnl_lose };
        self.realized_pnl
    }

    /// Hypothetical P&L if this leg wins or loses right now. A settled leg
    /// has no remaining risk — its outcome is already realized — so it
    /// contributes nothing to worst-case exposure.
    pub fn pnl_if(&self, won: bool) -> f64 {
        if self.settled || self.volume == 0.0 { return 0.0; }
        if won { self.pnl_win } else { self.pnl_lose }
    }
}

// ── Fixture book ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default)]
pub struct FixtureBook {
    pub fixture_id: i64,
    pub home:    LegBook,
    pub draw:    LegBook,
    pub away:    LegBook,
    pub over25:  LegBook,
    pub under25: LegBook,
}

impl FixtureBook {
    fn leg_mut(&mut self, leg: Leg) -> &mut LegBook {
        match leg {
            Leg::Home    => &mut self.home,
            Leg::Draw    => &mut self.draw,
            Leg::Away    => &mut self.away,
            Leg::Over25  => &mut self.over25,
            Leg::Under25 => &mut self.under25,
        }
    }

    fn leg(&self, leg: Leg) -> &LegBook {
        match leg {
            Leg::Home    => &self.home,
            Leg::Draw    => &self.draw,
            Leg::Away    => &self.away,
            Leg::Over25  => &self.over25,
            Leg::Under25 => &self.under25,
        }
    }

    pub fn apply(&mut self, leg: Leg, direction: Direction, probability: f64, stake: f64) {
        self.leg_mut(leg).apply(direction, probability, stake);
    }

    /// P&L of this fixture if the match resolves to `outcome`. The two
    /// markets are independent but not free: exactly one of 1X2 wins AND
    /// exactly one of Over/Under wins in every real resolution.
    pub fn pnl_if_outcome(&self, outcome: Outcome) -> f64 {
        use Leg::*;
        [Home, Draw, Away].iter()
            .map(|&l| self.leg(l).pnl_if(l == outcome.result))
            .sum::<f64>()
            + self.over25.pnl_if(outcome.over25)
            + self.under25.pnl_if(!outcome.over25)
    }

    /// Worst-case loss across the six real resolutions (3 results × 2 goal
    /// totals) — not per-leg, which would impossibly count Over2.5 and
    /// Under2.5 as both losing and overstate the risk of a hedged book.
    pub fn max_loss(&self) -> f64 {
        use Leg::*;
        let mut worst = 0.0f64;
        for result in [Home, Draw, Away] {
            for over25 in [false, true] {
                worst = worst.min(self.pnl_if_outcome(Outcome { result, over25 }));
            }
        }
        worst.abs()
    }

    /// Unrealized P&L at current fair value.
    pub fn unrealized_pnl(&self, fv: &FairValue) -> f64 {
        self.home.unrealized_pnl(fv.home_win)
            + self.draw.unrealized_pnl(fv.draw)
            + self.away.unrealized_pnl(fv.away_win)
            + self.over25.unrealized_pnl(fv.over_25)
            + self.under25.unrealized_pnl(fv.under_25)
    }

    /// Settle all five legs against the final outcome.
    pub fn settle(&mut self, outcome: Outcome) -> f64 {
        use Leg::*;
        [Home, Draw, Away].iter()
            .map(|&l| self.leg_mut(l).settle(l == outcome.result))
            .sum::<f64>()
            + self.over25.settle(outcome.over25)
            + self.under25.settle(!outcome.over25)
    }
}

// ── Portfolio ─────────────────────────────────────────────────────────────────

pub struct PositionManager {
    books:          HashMap<i64, FixtureBook>,
    pub capital_usdc: f64,
    pub realized_pnl: f64,
}

impl PositionManager {
    pub fn new(capital_usdc: f64) -> Self {
        Self { books: HashMap::new(), capital_usdc, realized_pnl: 0.0 }
    }

    pub fn apply_fill(&mut self, fill: &Fill) {
        let book = self.books.entry(fill.fixture_id)
            .or_insert_with(|| FixtureBook { fixture_id: fill.fixture_id, ..Default::default() });
        book.apply(fill.leg, fill.direction, fill.probability, fill.stake);
    }

    /// True if applying `fill` would push total worst-case exposure above
    /// `cfg.max_exposure_pct` of capital. Does not mutate state — used to
    /// gate incoming fills before committing them.
    pub fn would_breach_max_exposure(&self, fill: &Fill, cfg: &RiskConfig) -> bool {
        let mut book = self.books.get(&fill.fixture_id)
            .cloned()
            .unwrap_or_else(|| FixtureBook { fixture_id: fill.fixture_id, ..Default::default() });
        book.apply(fill.leg, fill.direction, fill.probability, fill.stake);

        let other_risk: f64 = self.books.iter()
            .filter(|(&id, _)| id != fill.fixture_id)
            .map(|(_, b)| b.max_loss())
            .sum();
        let total_risk = other_risk + book.max_loss();
        let pct = if self.capital_usdc > 0.0 { total_risk / self.capital_usdc } else { 0.0 };
        pct > cfg.max_exposure_pct
    }

    pub fn settle_fixture(&mut self, fixture_id: i64, outcome: Outcome) -> f64 {
        if let Some(book) = self.books.get_mut(&fixture_id) {
            let pnl = book.settle(outcome);
            self.realized_pnl += pnl;
            self.capital_usdc += pnl;
            pnl
        } else {
            0.0
        }
    }

    pub fn book(&self, fixture_id: i64) -> Option<&FixtureBook> {
        self.books.get(&fixture_id)
    }

    /// Fixtures with at least one applied fill — independent of whether the
    /// engine has seen market data for them.
    pub fn fixture_ids(&self) -> impl Iterator<Item = &i64> {
        self.books.keys()
    }

    /// Total unrealized P&L across all open fixtures.
    pub fn total_unrealized_pnl<'a>(&'a self, fair_values: impl Fn(i64) -> Option<&'a FairValue>) -> f64 {
        self.books.iter()
            .filter_map(|(&id, book)| fair_values(id).map(|fv| book.unrealized_pnl(fv)))
            .sum()
    }

    /// Sum of worst-case losses across all fixtures, as fraction of capital.
    pub fn exposure_pct(&self) -> f64 {
        let total_risk: f64 = self.books.values().map(|b| b.max_loss()).sum();
        if self.capital_usdc > 0.0 { total_risk / self.capital_usdc } else { 0.0 }
    }

    /// True if exposure exceeds circuit breaker threshold.
    pub fn is_circuit_broken(&self, cfg: &RiskConfig) -> bool {
        self.exposure_pct() >= cfg.circuit_breaker_pct
    }

    /// Exposure level relative to normal risk capacity. Yellow/red config
    /// values are utilization fractions of `max_exposure_pct`; the circuit
    /// breaker remains an absolute fraction of capital.
    pub fn exposure_level(&self, cfg: &RiskConfig) -> ExposureLevel {
        let pct = self.exposure_pct();
        let utilization = if cfg.max_exposure_pct > 0.0 {
            pct / cfg.max_exposure_pct
        } else {
            f64::INFINITY
        };
        if pct >= cfg.circuit_breaker_pct { ExposureLevel::CircuitBreaker }
        else if utilization >= cfg.red_threshold_pct { ExposureLevel::Red }
        else if utilization >= cfg.yellow_threshold_pct { ExposureLevel::Yellow }
        else { ExposureLevel::Green }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExposureLevel { Green, Yellow, Red, CircuitBreaker }

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FairValue;

    fn test_fill(leg: Leg, dir: Direction, prob: f64, stake: f64) -> Fill {
        Fill { fixture_id: 1, leg, direction: dir, probability: prob, stake, timestamp_ms: 0 }
    }

    fn test_fv(h: f64, d: f64, a: f64) -> FairValue {
        FairValue { home_win: h, draw: d, away_win: a,
                    over_25: 0.5, under_25: 0.5, lambda_home: 0.0, lambda_away: 0.0 }
    }

    fn test_risk() -> RiskConfig {
        RiskConfig { capital_usdc: 1000.0, max_exposure_pct: 0.10,
                     yellow_threshold_pct: 0.70, red_threshold_pct: 0.90,
                     circuit_breaker_pct: 0.20 }
    }

    #[test]
    fn test_vwap_two_fills() {
        let mut book = LegBook::default();
        book.apply(Direction::Long, 0.60, 100.0);
        book.apply(Direction::Long, 0.40, 100.0);
        // VWAP = (0.60*100 + 0.40*100) / 200 = 0.50
        assert!((book.avg_prob - 0.50).abs() < 1e-9, "avg_prob={}", book.avg_prob);
        assert!((book.net_stake - 200.0).abs() < 1e-9);
        assert_eq!(book.fill_count, 2);
    }

    #[test]
    fn test_fill_count_tracks_both_directions() {
        let mut book = LegBook::default();
        book.apply(Direction::Long, 0.60, 100.0);
        book.apply(Direction::Short, 0.55, 40.0);
        book.apply(Direction::Long, 0.58, 20.0);
        // Net stake nets two-sided flow down to a small number, but the
        // fill count must still reflect all three trades that happened.
        assert_eq!(book.fill_count, 3);
    }

    #[test]
    fn test_long_win_pnl() {
        let mut book = LegBook::default();
        book.apply(Direction::Long, 0.50, 100.0); // odds 2.0
        // Win: gain 100 × (2.0 - 1) = 100
        assert!((book.pnl_if(true)  - 100.0).abs() < 1e-9, "win pnl");
        // Lose: lose 100
        assert!((book.pnl_if(false) + 100.0).abs() < 1e-9, "lose pnl");
    }

    #[test]
    fn test_short_win_pnl() {
        let mut book = LegBook::default();
        book.apply(Direction::Short, 0.50, 100.0); // laid at odds 2.0
        // Win (outcome happens, we laid): lose 100 × (2.0 - 1) = -100
        assert!((book.pnl_if(true)  + 100.0).abs() < 1e-9, "short win pnl");
        // Lose (outcome doesn't happen, we laid): gain 100
        assert!((book.pnl_if(false) - 100.0).abs() < 1e-9, "short lose pnl");
    }

    #[test]
    fn test_unrealized_pnl_long_above_fair() {
        let mut book = LegBook::default();
        book.apply(Direction::Long, 0.40, 100.0); // bought cheap
        // Fair is now 0.60 → unrealized = 100 × (0.60/0.40 - 1) = +50
        let upnl = book.unrealized_pnl(0.60);
        assert!((upnl - 50.0).abs() < 1e-9, "upnl={upnl}");
    }

    #[test]
    fn test_settle_long_win() {
        let mut book = LegBook::default();
        book.apply(Direction::Long, 0.50, 100.0);
        let pnl = book.settle(true);
        assert!((pnl - 100.0).abs() < 1e-9, "settled win pnl={pnl}");
        assert!(book.settled);
        // Second settle realizes nothing new
        assert_eq!(book.settle(true), 0.0);
        assert!((book.realized_pnl - 100.0).abs() < 1e-9);
    }

    #[test]
    fn test_fixture_max_loss() {
        let mut book = FixtureBook { fixture_id: 1, ..Default::default() };
        // Long 100 on home at 0.50 (odds 2.0)
        book.apply(Leg::Home, Direction::Long, 0.50, 100.0);
        // If home wins: +100. If draw wins: -100. If away wins: -100.
        // max_loss = 100
        assert!((book.max_loss() - 100.0).abs() < 1e-9, "max_loss={}", book.max_loss());
    }

    #[test]
    fn test_balanced_book_low_risk() {
        let mut book = FixtureBook { fixture_id: 1, ..Default::default() };
        book.apply(Leg::Home, Direction::Long,  0.60, 60.0);
        book.apply(Leg::Draw, Direction::Long,  0.30, 30.0);
        book.apply(Leg::Away, Direction::Long,  0.10, 10.0);
        // Perfectly matched book: win/loss is equal regardless of outcome
        let pnl_h = book.pnl_if_outcome(Outcome { result: Leg::Home, over25: false });
        let pnl_d = book.pnl_if_outcome(Outcome { result: Leg::Draw, over25: false });
        let pnl_a = book.pnl_if_outcome(Outcome { result: Leg::Away, over25: false });
        // Each outcome: winner gains (1/p - 1)*stake, losers lose their stake
        // home wins: +60*(1/0.6-1) - 30 - 10 = +40 - 40 = 0
        assert!((pnl_h).abs() < 1e-6, "pnl_if_home={pnl_h}");
        assert!((pnl_d).abs() < 1e-6, "pnl_if_draw={pnl_d}");
        assert!((pnl_a).abs() < 1e-6, "pnl_if_away={pnl_a}");
    }

    #[test]
    fn test_position_manager_exposure_pct() {
        let mut pm = PositionManager::new(1000.0);
        pm.apply_fill(&test_fill(Leg::Home, Direction::Long, 0.50, 100.0));
        // max_loss = 100, capital = 1000 → 10%
        assert!((pm.exposure_pct() - 0.10).abs() < 1e-9);
    }

    #[test]
    fn test_circuit_breaker() {
        let mut pm = PositionManager::new(1000.0);
        // 20% exposure triggers circuit breaker
        pm.apply_fill(&test_fill(Leg::Home, Direction::Long, 0.50, 200.0));
        assert!(pm.is_circuit_broken(&test_risk()));
    }

    #[test]
    fn test_exposure_level_green() {
        let mut pm = PositionManager::new(1000.0);
        pm.apply_fill(&test_fill(Leg::Home, Direction::Long, 0.50, 50.0)); // 5%
        assert_eq!(pm.exposure_level(&test_risk()), ExposureLevel::Green);
    }

    #[test]
    fn test_exposure_levels_use_normal_limit_utilization() {
        let mut yellow = PositionManager::new(1000.0);
        yellow.apply_fill(&test_fill(Leg::Home, Direction::Long, 0.50, 75.0));
        assert_eq!(yellow.exposure_level(&test_risk()), ExposureLevel::Yellow);

        let mut red = PositionManager::new(1000.0);
        red.apply_fill(&test_fill(Leg::Home, Direction::Long, 0.50, 95.0));
        assert_eq!(red.exposure_level(&test_risk()), ExposureLevel::Red);
    }

    #[test]
    fn test_settle_and_realized_pnl() {
        let mut pm = PositionManager::new(1000.0);
        pm.apply_fill(&test_fill(Leg::Home, Direction::Long, 0.50, 100.0));
        let pnl = pm.settle_fixture(1, Outcome { result: Leg::Home, over25: true });
        assert!((pnl - 100.0).abs() < 1e-9, "realized={pnl}");
        assert!((pm.realized_pnl - 100.0).abs() < 1e-9);
        assert!((pm.capital_usdc - 1100.0).abs() < 1e-9, "wins credit capital");
    }

    #[test]
    fn test_settle_both_markets_independently() {
        // Long Home and long Over2.5; a 2-1 home win resolves BOTH as won —
        // Over2.5 must not be settled as a loser just because Home "won".
        let mut pm = PositionManager::new(1000.0);
        pm.apply_fill(&test_fill(Leg::Home,   Direction::Long, 0.50, 100.0));
        pm.apply_fill(&test_fill(Leg::Over25, Direction::Long, 0.50, 50.0));
        let pnl = pm.settle_fixture(1, Outcome { result: Leg::Home, over25: true });
        assert!((pnl - 150.0).abs() < 1e-9, "realized={pnl}");
    }

    #[test]
    fn test_settled_book_frees_exposure() {
        // Once a fixture settles, its stakes are realized — the risk gate
        // must stop counting them or finished matches choke new quoting.
        let mut pm = PositionManager::new(1000.0);
        pm.apply_fill(&test_fill(Leg::Home, Direction::Long, 0.50, 100.0));
        assert!((pm.exposure_pct() - 0.10).abs() < 1e-9);
        pm.settle_fixture(1, Outcome { result: Leg::Away, over25: false });
        assert!(pm.exposure_pct() < 1e-9, "exposure={}", pm.exposure_pct());
    }

    #[test]
    fn test_max_loss_hedged_over_under_is_zero() {
        // Long Over2.5 and long Under2.5 with equal stakes at even odds:
        // exactly one of them wins in every real resolution, so the book is
        // flat — max_loss must not pretend both can lose at once.
        let mut book = FixtureBook { fixture_id: 1, ..Default::default() };
        book.apply(Leg::Over25,  Direction::Long, 0.50, 100.0);
        book.apply(Leg::Under25, Direction::Long, 0.50, 100.0);
        assert!(book.max_loss() < 1e-9, "max_loss={}", book.max_loss());
    }

    #[test]
    fn test_unrealized_pnl_via_manager() {
        let mut pm = PositionManager::new(1000.0);
        pm.apply_fill(&test_fill(Leg::Home, Direction::Long, 0.40, 100.0));
        let fv = test_fv(0.60, 0.30, 0.10);
        let fv_map: HashMap<i64, FairValue> = [(1i64, fv)].into_iter().collect();
        let upnl = pm.total_unrealized_pnl(|id| fv_map.get(&id));
        // 100 × (0.60/0.40 - 1) = +50
        assert!((upnl - 50.0).abs() < 1e-9, "unrealized={upnl}");
    }
}

#[cfg(test)]
mod spread_bug_tests {
    use super::*;

    #[test]
    fn test_matched_long_short_captures_spread() {
        // The MM's whole business: back at bid 0.48, lay at ask 0.52, same
        // stake. That's a locked-in spread profit if the outcome happens
        // (and zero if not) — settlement must not destroy it.
        let mut leg = LegBook::default();
        leg.apply(Direction::Long, 0.48, 10.0);
        leg.apply(Direction::Short, 0.52, 10.0);

        let pnl_won = leg.pnl_if(true);
        assert!(pnl_won > 1.5 && pnl_won < 1.7,
            "matched flow must keep the spread: expected ~+1.60, got {pnl_won:+.4}");
    }
}
