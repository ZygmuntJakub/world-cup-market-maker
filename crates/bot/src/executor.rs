//! Fail-closed, batch-aware Polymarket order preparation.
//!
//! The CLOB can return mixed results for a batch and FOK is atomic only per
//! order. Pending baskets are therefore reserved at their full orphan cost.
//! Wallet signing, submission, heartbeat and reconciliation remain behind a
//! separate adapter; this policy layer cannot transmit orders.

use crate::config::ExecutionConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderIntent {
    pub token_id: String,
    pub side: Side,
    pub price: f64,
    pub size: f64,
    pub tick_size: f64,
    pub min_order_size: f64,
    pub neg_risk: bool,
    pub fee_rate: f64,
    pub book_sampled_at_ms: u64,
    pub book_hash: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BatchIntent {
    /// Stable scanner-generated identifier; retries must reuse it.
    pub opportunity_id: String,
    pub legs: Vec<OrderIntent>,
    /// Minimum payout across every valid resolution of the relation.
    pub guaranteed_payout_usdc: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RiskSnapshot {
    pub capital_usdc: f64,
    pub exposure_pct: f64,
    pub max_exposure_pct: f64,
    pub available_pusd: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PreparedOrder {
    pub client_order_id: String,
    pub intent: OrderIntent,
    pub worst_notional_pusd: f64,
    pub worst_fee_pusd: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PreparedBatch {
    pub opportunity_id: String,
    pub orders: Vec<PreparedOrder>,
    pub worst_cost_pusd: f64,
    pub worst_fees_pusd: f64,
    pub locked_profit_pusd: f64,
    pub reserved_orphan_loss_pusd: f64,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RejectReason {
    Disabled,
    KillSwitch,
    LiveAdapterUnavailable,
    EmptyBatch,
    InvalidOpportunity,
    DuplicateToken,
    UnsupportedSide,
    InvalidToken,
    InvalidPrice,
    InvalidSize,
    InvalidMinimumSize,
    InvalidTickSize,
    PriceOffTick,
    MissingBookHash,
    FutureBook,
    StaleBook,
    OrderLimit,
    BatchLimit,
    EdgeTooSmall,
    OrphanLimit,
    InsufficientBalance,
    ExposureLimit,
}

pub struct Executor {
    cfg: ExecutionConfig,
}

impl Executor {
    pub fn new(cfg: ExecutionConfig) -> Self {
        Self { cfg }
    }

    pub fn prepare_batch(
        &self,
        batch: BatchIntent,
        risk: RiskSnapshot,
        now_ms: u64,
    ) -> Result<PreparedBatch, RejectReason> {
        if !self.cfg.enabled {
            return Err(RejectReason::Disabled);
        }
        if self.cfg.kill_switch {
            return Err(RejectReason::KillSwitch);
        }
        if !self.cfg.dry_run {
            return Err(RejectReason::LiveAdapterUnavailable);
        }
        if batch.legs.len() < 2 {
            return Err(RejectReason::EmptyBatch);
        }
        if batch.opportunity_id.is_empty()
            || !batch.guaranteed_payout_usdc.is_finite()
            || batch.guaranteed_payout_usdc <= 0.0
        {
            return Err(RejectReason::InvalidOpportunity);
        }
        let mut tokens = std::collections::HashSet::new();
        let mut orders = Vec::with_capacity(batch.legs.len());
        for (index, intent) in batch.legs.into_iter().enumerate() {
            validate_leg(&intent, now_ms, self.cfg.max_book_age_secs)?;
            if intent.side != Side::Buy {
                return Err(RejectReason::UnsupportedSide);
            }
            if !tokens.insert(intent.token_id.clone()) {
                return Err(RejectReason::DuplicateToken);
            }
            let notional = intent.price * intent.size;
            if notional > self.cfg.max_order_usdc {
                return Err(RejectReason::OrderLimit);
            }
            let fee = taker_fee(intent.size, intent.price, intent.fee_rate);
            orders.push(PreparedOrder {
                client_order_id: deterministic_id(&batch.opportunity_id, index, &intent),
                intent,
                worst_notional_pusd: notional,
                worst_fee_pusd: fee,
            });
        }

        let cost: f64 = orders.iter().map(|order| order.worst_notional_pusd).sum();
        let fees: f64 = orders.iter().map(|order| order.worst_fee_pusd).sum();
        let all_in = cost + fees;
        if !self.cfg.max_batch_usdc.is_finite()
            || self.cfg.max_batch_usdc <= 0.0
            || all_in > self.cfg.max_batch_usdc
        {
            return Err(RejectReason::BatchLimit);
        }
        let profit = batch.guaranteed_payout_usdc - all_in;
        let edge_bps = profit / batch.guaranteed_payout_usdc * 10_000.0;
        if !profit.is_finite() || edge_bps < self.cfg.min_edge_bps as f64 {
            return Err(RejectReason::EdgeTooSmall);
        }
        // A mixed batch can strand every losing token that happened to fill.
        let orphan_reserve = all_in;
        if !self.cfg.max_orphan_loss_usdc.is_finite()
            || self.cfg.max_orphan_loss_usdc <= 0.0
            || orphan_reserve > self.cfg.max_orphan_loss_usdc
        {
            return Err(RejectReason::OrphanLimit);
        }
        if !risk.available_pusd.is_finite() || all_in > risk.available_pusd {
            return Err(RejectReason::InsufficientBalance);
        }
        if !risk.capital_usdc.is_finite()
            || risk.capital_usdc <= 0.0
            || !risk.exposure_pct.is_finite()
            || !risk.max_exposure_pct.is_finite()
            || risk.max_exposure_pct <= 0.0
            || risk.exposure_pct + orphan_reserve / risk.capital_usdc > risk.max_exposure_pct
        {
            return Err(RejectReason::ExposureLimit);
        }

        Ok(PreparedBatch {
            opportunity_id: batch.opportunity_id,
            orders,
            worst_cost_pusd: cost,
            worst_fees_pusd: fees,
            locked_profit_pusd: profit,
            reserved_orphan_loss_pusd: orphan_reserve,
            dry_run: true,
        })
    }
}

fn validate_leg(intent: &OrderIntent, now_ms: u64, max_age_secs: u64) -> Result<(), RejectReason> {
    if intent.token_id.is_empty() || !intent.token_id.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(RejectReason::InvalidToken);
    }
    if !intent.price.is_finite() || intent.price <= 0.0 || intent.price >= 1.0 {
        return Err(RejectReason::InvalidPrice);
    }
    if !intent.size.is_finite() || intent.size <= 0.0 {
        return Err(RejectReason::InvalidSize);
    }
    if !intent.min_order_size.is_finite()
        || intent.min_order_size <= 0.0
        || intent.size < intent.min_order_size
    {
        return Err(RejectReason::InvalidMinimumSize);
    }
    if !valid_tick(intent.tick_size) {
        return Err(RejectReason::InvalidTickSize);
    }
    if !is_on_tick(intent.price, intent.tick_size) {
        return Err(RejectReason::PriceOffTick);
    }
    if intent.book_hash.is_empty() {
        return Err(RejectReason::MissingBookHash);
    }
    if intent.book_sampled_at_ms > now_ms {
        return Err(RejectReason::FutureBook);
    }
    if now_ms - intent.book_sampled_at_ms > max_age_secs.saturating_mul(1_000) {
        return Err(RejectReason::StaleBook);
    }
    if !intent.fee_rate.is_finite() || intent.fee_rate < 0.0 {
        return Err(RejectReason::InvalidOpportunity);
    }
    Ok(())
}

fn valid_tick(tick: f64) -> bool {
    tick.is_finite()
        && [0.1, 0.01, 0.0025, 0.001, 0.0001]
            .iter()
            .any(|candidate| (tick - candidate).abs() < 1e-12)
}

fn is_on_tick(price: f64, tick: f64) -> bool {
    let ticks = price / tick;
    (ticks - ticks.round()).abs() < 1e-9
}

fn taker_fee(shares: f64, price: f64, rate: f64) -> f64 {
    // Round upward to five decimals so policy never creates edge from rounding.
    (shares * rate * price * (1.0 - price) * 100_000.0).ceil() / 100_000.0
}

fn deterministic_id(opportunity_id: &str, index: usize, intent: &OrderIntent) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(opportunity_id.as_bytes());
    hash.update(index.to_be_bytes());
    hash.update(intent.token_id.as_bytes());
    hash.update(intent.price.to_bits().to_be_bytes());
    hash.update(intent.size.to_bits().to_be_bytes());
    format!("pm-{}", &format!("{:x}", hash.finalize())[..24])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ExecutionConfig {
        ExecutionConfig {
            enabled: true,
            max_order_usdc: 10.0,
            max_batch_usdc: 25.0,
            max_orphan_loss_usdc: 25.0,
            min_edge_bps: 100,
            ..ExecutionConfig::default()
        }
    }

    fn leg(token: &str, price: f64) -> OrderIntent {
        OrderIntent {
            token_id: token.into(),
            side: Side::Buy,
            price,
            size: 5.0,
            tick_size: 0.01,
            min_order_size: 5.0,
            neg_risk: true,
            fee_rate: 0.03,
            book_sampled_at_ms: 10_000,
            book_hash: format!("hash-{token}"),
        }
    }

    fn batch() -> BatchIntent {
        BatchIntent {
            opportunity_id: "fixture-1:basket:42".into(),
            legs: vec![leg("1", 0.4), leg("2", 0.3), leg("3", 0.2)],
            guaranteed_payout_usdc: 5.0,
        }
    }

    fn risk() -> RiskSnapshot {
        RiskSnapshot {
            capital_usdc: 1_000.0,
            exposure_pct: 0.01,
            max_exposure_pct: 0.10,
            available_pusd: 100.0,
        }
    }

    #[test]
    fn prepares_and_reserves_a_complete_batch() {
        let prepared = Executor::new(config())
            .prepare_batch(batch(), risk(), 12_000)
            .unwrap();
        assert_eq!(prepared.orders.len(), 3);
        assert!(prepared.locked_profit_pusd > 0.0);
        assert_eq!(
            prepared.reserved_orphan_loss_pusd,
            prepared.worst_cost_pusd + prepared.worst_fees_pusd
        );
    }

    #[test]
    fn retry_ids_are_stable_across_wall_clock_time() {
        let executor = Executor::new(config());
        let a = executor.prepare_batch(batch(), risk(), 12_000).unwrap();
        let b = executor.prepare_batch(batch(), risk(), 13_000).unwrap();
        assert_eq!(a.orders[0].client_order_id, b.orders[0].client_order_id);
    }

    #[test]
    fn projected_orphan_exposure_is_gated() {
        let mut full = risk();
        full.exposure_pct = 0.096;
        assert_eq!(
            Executor::new(config()).prepare_batch(batch(), full, 12_000),
            Err(RejectReason::ExposureLimit)
        );
    }

    #[test]
    fn live_mode_and_kill_switch_fail_closed() {
        let mut cfg = config();
        cfg.dry_run = false;
        assert_eq!(
            Executor::new(cfg).prepare_batch(batch(), risk(), 12_000),
            Err(RejectReason::LiveAdapterUnavailable)
        );
        let mut cfg = config();
        cfg.kill_switch = true;
        assert_eq!(
            Executor::new(cfg).prepare_batch(batch(), risk(), 12_000),
            Err(RejectReason::KillSwitch)
        );
    }

    #[test]
    fn future_stale_off_tick_and_duplicate_legs_are_rejected() {
        let mut future = batch();
        future.legs[0].book_sampled_at_ms = 13_000;
        assert_eq!(
            Executor::new(config()).prepare_batch(future, risk(), 12_000),
            Err(RejectReason::FutureBook)
        );

        let mut off_tick = batch();
        off_tick.legs[0].price = 0.405;
        assert_eq!(
            Executor::new(config()).prepare_batch(off_tick, risk(), 12_000),
            Err(RejectReason::PriceOffTick)
        );

        let mut duplicate = batch();
        duplicate.legs[1].token_id = duplicate.legs[0].token_id.clone();
        assert_eq!(
            Executor::new(config()).prepare_batch(duplicate, risk(), 12_000),
            Err(RejectReason::DuplicateToken)
        );

        let mut sell = batch();
        sell.legs[0].side = Side::Sell;
        assert_eq!(
            Executor::new(config()).prepare_batch(sell, risk(), 12_000),
            Err(RejectReason::UnsupportedSide)
        );
    }
}
