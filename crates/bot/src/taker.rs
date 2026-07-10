//! Simulated counterparty that randomly hits the bot's live quotes.
//!
//! Real order flow from other TxLINE agents doesn't exist yet, so this
//! stands in for it: on every market event it may pick a random fixture leg
//! and trade against whatever quote the engine is currently showing. The
//! RNG is seeded, so a replayed match always produces the same trade
//! sequence — the demo is reproducible even though the "market" looks random.

use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};

use crate::config::TakerConfig;
use crate::engine::Engine;
use crate::position::{Direction, Fill, Leg};
use crate::quoting::{LegQuote, MarketQuote};

const ALL_LEGS: [Leg; 5] = [Leg::Home, Leg::Draw, Leg::Away, Leg::Over25, Leg::Under25];

pub struct Taker {
    rng: StdRng,
    cfg: TakerConfig,
}

impl Taker {
    pub fn new(cfg: TakerConfig) -> Self {
        Self { rng: StdRng::seed_from_u64(cfg.seed), cfg }
    }

    /// Called once per market event for `fixture_id`. May return a `Fill`
    /// representing the simulated counterparty hitting our bid or ask —
    /// the caller decides whether to accept it (see `Engine::try_apply_fill`).
    pub fn maybe_trade(&mut self, engine: &Engine, fixture_id: i64, timestamp_ms: u64) -> Option<Fill> {
        if !self.rng.gen_bool(self.cfg.trade_probability.clamp(0.0, 1.0)) {
            return None;
        }
        let quote = engine.quote(fixture_id)?;
        if quote.skip {
            return None;
        }

        let leg = *ALL_LEGS.choose(&mut self.rng).expect("ALL_LEGS is non-empty");
        let leg_quote = leg_quote(quote, leg);
        // A zeroed quote means no market is offered on this leg (extreme-
        // probability band) — nothing to hit.
        if leg_quote.bid_prob <= 0.0 || leg_quote.ask_prob <= 0.0 {
            return None;
        }

        // Taker buys → hits our ask, we go Short (lay).
        // Taker sells → hits our bid, we go Long (back).
        let (direction, probability) = if self.rng.gen_bool(0.5) {
            (Direction::Short, leg_quote.ask_prob)
        } else {
            (Direction::Long, leg_quote.bid_prob)
        };

        let stake = self.rng.gen_range(self.cfg.min_stake_usdc..=self.cfg.max_stake_usdc);

        Some(Fill { fixture_id, leg, direction, probability, stake, timestamp_ms })
    }
}

fn leg_quote(quote: &MarketQuote, leg: Leg) -> &LegQuote {
    match leg {
        Leg::Home => &quote.home,
        Leg::Draw => &quote.draw,
        Leg::Away => &quote.away,
        Leg::Over25 => &quote.over_25,
        Leg::Under25 => &quote.under_25,
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{QuotingConfig, RiskConfig};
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

    fn taker_cfg(probability: f64) -> TakerConfig {
        TakerConfig { trade_probability: probability, min_stake_usdc: 5.0, max_stake_usdc: 50.0, seed: 7 }
    }

    fn engine_with_quote(fixture_id: i64) -> Engine {
        let mut engine = Engine::new(test_quoting_cfg(), test_risk_cfg());
        engine.on_odds(&OddsSnapshot {
            fixture_id,
            home_odds: 1.80,
            draw_odds: 3.20,
            away_odds: 8.00,
            in_running: true,
            timestamp_ms: 1000,
        });
        engine
    }

    #[test]
    fn test_never_trades_with_zero_probability() {
        let engine = engine_with_quote(1);
        let mut taker = Taker::new(taker_cfg(0.0));
        for i in 0..50 {
            assert!(taker.maybe_trade(&engine, 1, 1000 + i).is_none());
        }
    }

    #[test]
    fn test_always_trades_with_full_probability() {
        let engine = engine_with_quote(1);
        let mut taker = Taker::new(taker_cfg(1.0));
        let fill = taker.maybe_trade(&engine, 1, 1000).expect("should trade");
        assert_eq!(fill.fixture_id, 1);
        assert!(fill.stake >= 5.0 && fill.stake <= 50.0);
        assert!(fill.probability > 0.0 && fill.probability < 1.0);
    }

    #[test]
    fn test_no_trade_without_a_quote() {
        let engine = Engine::new(test_quoting_cfg(), test_risk_cfg()); // no odds seen yet
        let mut taker = Taker::new(taker_cfg(1.0));
        assert!(taker.maybe_trade(&engine, 1, 1000).is_none());
    }

    #[test]
    fn test_seeded_taker_is_deterministic() {
        let engine = engine_with_quote(1);
        let mut taker_a = Taker::new(taker_cfg(1.0));
        let mut taker_b = Taker::new(taker_cfg(1.0));

        let fills_a: Vec<_> = (0..20).map(|i| taker_a.maybe_trade(&engine, 1, 1000 + i)).collect();
        let fills_b: Vec<_> = (0..20).map(|i| taker_b.maybe_trade(&engine, 1, 1000 + i)).collect();

        for (a, b) in fills_a.iter().zip(fills_b.iter()) {
            let (a, b) = (a.as_ref().unwrap(), b.as_ref().unwrap());
            assert_eq!(a.leg, b.leg);
            assert_eq!(a.direction, b.direction);
            assert!((a.stake - b.stake).abs() < 1e-9);
            assert!((a.probability - b.probability).abs() < 1e-9);
        }
    }
}
