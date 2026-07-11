use serde::Deserialize;

#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    pub txline: TxLineConfig,
    pub risk: RiskConfig,
    pub quoting: QuotingConfig,
    pub web: WebConfig,
    pub taker: TakerConfig,
    /// Optional — defaults target devnet, matching the TxLINE dev feed.
    #[serde(default)]
    pub solana: SolanaConfig,
    /// Optional — read-only Polymarket polling, on by default.
    #[serde(default)]
    pub polymarket: PolymarketConfig,
    /// Order preparation and submission policy. Disabled and dry-run by default.
    #[serde(default)]
    pub execution: ExecutionConfig,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct ExecutionConfig {
    pub enabled: bool,
    /// Live submission remains unavailable until an authenticated adapter is configured.
    pub dry_run: bool,
    /// Operational emergency stop. This wins over every other setting.
    pub kill_switch: bool,
    pub max_order_usdc: f64,
    pub max_batch_usdc: f64,
    pub max_orphan_loss_usdc: f64,
    pub max_book_age_secs: u64,
    pub min_edge_bps: u32,
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dry_run: true,
            kill_switch: false,
            max_order_usdc: 10.0,
            max_batch_usdc: 25.0,
            max_orphan_loss_usdc: 10.0,
            max_book_age_secs: 5,
            min_edge_bps: 100,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct TxLineConfig {
    pub jwt: String,
    pub api_token: String,
    pub base_url: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct RiskConfig {
    pub capital_usdc: f64,
    pub max_exposure_pct: f64,
    /// Yellow/red are utilization fractions of `max_exposure_pct` (0..1).
    pub yellow_threshold_pct: f64,
    pub red_threshold_pct: f64,
    /// Absolute fraction of capital reserved for catastrophic exposure.
    pub circuit_breaker_pct: f64,
}

#[derive(Debug, Deserialize, Clone)]
pub struct QuotingConfig {
    pub base_spread: f64,
    pub post_goal_mult: f64,
    pub endgame_mult: f64,
    pub quote_refresh_secs: u64,
    pub offer_expiry_secs: u64,
    pub divergence_threshold: f64,
    pub divergence_mult: f64,
    /// Venue-shock trigger: Polymarket mid jumping ≥ this (any leg, vs ~30s
    /// back) while our fair is quiet means the venue saw something our
    /// pipeline hasn't — widen defensively before the stale quote is picked
    /// off. Thresholds validated by scripts/analysis/venue_shock_backtest.py
    /// (87% of goals caught with a median 72s of early warning at 0.05;
    /// 0.08 trades a little coverage for half the false fires).
    #[serde(default = "default_venue_shock_theta")]
    pub venue_shock_theta: f64,
    /// Our own fair must have moved less than this over the same window for
    /// the jump to count as "the venue knows something we don't".
    #[serde(default = "default_venue_shock_fair_quiet")]
    pub venue_shock_fair_quiet: f64,
    /// Spread multiplier while a venue shock is active.
    #[serde(default = "default_venue_shock_mult")]
    pub venue_shock_mult: f64,
}

fn default_venue_shock_theta() -> f64 { 0.08 }
fn default_venue_shock_fair_quiet() -> f64 { 0.03 }
fn default_venue_shock_mult() -> f64 { 3.0 }

#[derive(Debug, Deserialize, Clone)]
pub struct WebConfig {
    pub port: u16,
}

#[derive(Debug, Deserialize, Clone)]
pub struct TakerConfig {
    /// Probability [0,1] that the simulated counterparty attempts a trade
    /// on any given market event.
    pub trade_probability: f64,
    pub min_stake_usdc: f64,
    pub max_stake_usdc: f64,
    /// RNG seed — fixed so a replayed demo reproduces the same trade sequence.
    pub seed: u64,
}

/// On-chain settlement verification (read-only `validate_stat` simulations
/// against the Txoracle program — no wallet, no fees).
#[derive(Debug, Deserialize, Clone)]
pub struct SolanaConfig {
    #[serde(default = "default_solana_enabled")]
    pub enabled: bool,
    /// Tried in order — public devnet RPCs individually flake (expired
    /// certs, rate limits), so verification falls through the list.
    #[serde(default = "default_solana_rpc")]
    pub rpc_urls: Vec<String>,
    /// Txoracle program id (default: devnet deployment).
    #[serde(default = "default_solana_program")]
    pub program_id: String,
    /// Any funded system account — simulation needs an existing fee payer
    /// but no signature. Default: TxODDS' oracle publisher.
    #[serde(default = "default_solana_fee_payer")]
    pub fee_payer: String,
    /// Path to the notary keypair (Solana CLI JSON format). When set, the
    /// bot autonomously notarizes its settlement track record on devnet
    /// via Memo transactions — see `notary.rs`. Generated on first use;
    /// the account must be funded (devnet airdrop) to pay memo fees.
    /// Absent = notarization disabled.
    #[serde(default)]
    pub notary_keypair_path: Option<String>,
}

/// Read-only Polymarket price polling for the cross-venue divergence radar.
#[derive(Debug, Deserialize, Clone)]
pub struct PolymarketConfig {
    #[serde(default = "default_poly_enabled")]
    pub enabled: bool,
    #[serde(default = "default_poly_gamma")]
    pub gamma_url: String,
    #[serde(default = "default_poly_clob")]
    pub clob_url: String,
    /// Every sample is appended here (one NDJSON file per day) joined with
    /// our own fair value — the dataset for cross-venue markout analysis.
    /// Venue prices are irreproducible after the fact, unlike our own
    /// engine state. Empty string disables.
    #[serde(default = "default_poly_samples_dir")]
    pub samples_dir: String,
}

fn default_poly_enabled() -> bool { true }
fn default_poly_gamma() -> String { "https://gamma-api.polymarket.com".into() }
fn default_poly_clob() -> String { "https://clob.polymarket.com".into() }
fn default_poly_samples_dir() -> String { "recordings/analytics".into() }

impl Default for PolymarketConfig {
    fn default() -> Self {
        Self {
            enabled: default_poly_enabled(),
            gamma_url: default_poly_gamma(),
            clob_url: default_poly_clob(),
            samples_dir: default_poly_samples_dir(),
        }
    }
}

fn default_solana_enabled() -> bool { true }
fn default_solana_rpc() -> Vec<String> {
    vec![
        "https://api.devnet.solana.com".into(),
        "https://solana-devnet.api.onfinality.io/public".into(),
    ]
}
fn default_solana_program() -> String { "6pW64gN1s2uqjHkn1unFeEjAwJkPGHoppGvS715wyP2J".into() }
fn default_solana_fee_payer() -> String { "7jKowNzrDTttsVEVGJzDpvX19H2hpWsxYcZix5feKxSg".into() }

impl Default for SolanaConfig {
    fn default() -> Self {
        Self {
            enabled: default_solana_enabled(),
            rpc_urls: default_solana_rpc(),
            program_id: default_solana_program(),
            fee_payer: default_solana_fee_payer(),
            notary_keypair_path: None,
        }
    }
}

impl Config {
    pub fn from_file(path: &str) -> Result<Self, crate::error::BotError> {
        let contents = std::fs::read_to_string(path)
            .map_err(|e| crate::error::BotError::Config(e.to_string()))?;
        let config: Self = toml::from_str(&contents)
            .map_err(|e| crate::error::BotError::Config(e.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), crate::error::BotError> {
        let invalid = |message: &str| Err(crate::error::BotError::Config(message.into()));
        if !self.risk.capital_usdc.is_finite() || self.risk.capital_usdc <= 0.0 {
            return invalid("risk.capital_usdc must be positive and finite");
        }
        if !self.risk.max_exposure_pct.is_finite()
            || !(0.0..=1.0).contains(&self.risk.max_exposure_pct)
            || self.risk.max_exposure_pct == 0.0
        {
            return invalid("risk.max_exposure_pct must be in (0, 1]");
        }
        if !(0.0..=1.0).contains(&self.risk.yellow_threshold_pct)
            || !(self.risk.yellow_threshold_pct..=1.0).contains(&self.risk.red_threshold_pct)
        {
            return invalid("risk utilization thresholds must satisfy 0 <= yellow <= red <= 1");
        }
        if !self.risk.circuit_breaker_pct.is_finite()
            || self.risk.circuit_breaker_pct < self.risk.max_exposure_pct
            || self.risk.circuit_breaker_pct > 1.0
        {
            return invalid("risk.circuit_breaker_pct must be between max exposure and 1");
        }
        if !self.taker.trade_probability.is_finite()
            || !(0.0..=1.0).contains(&self.taker.trade_probability)
            || !self.taker.min_stake_usdc.is_finite()
            || !self.taker.max_stake_usdc.is_finite()
            || self.taker.min_stake_usdc <= 0.0
            || self.taker.max_stake_usdc < self.taker.min_stake_usdc
        {
            return invalid("taker probability/stake bounds are invalid");
        }
        let execution = &self.execution;
        if !execution.max_order_usdc.is_finite()
            || !execution.max_batch_usdc.is_finite()
            || !execution.max_orphan_loss_usdc.is_finite()
            || execution.max_order_usdc <= 0.0
            || execution.max_batch_usdc < execution.max_order_usdc
            || execution.max_orphan_loss_usdc <= 0.0
            || execution.max_orphan_loss_usdc > execution.max_batch_usdc
            || execution.max_book_age_secs == 0
        {
            return invalid("execution limits must be positive, finite, and internally ordered");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_deserializes_from_toml() {
        let toml = r#"
            [txline]
            jwt = "test_jwt"
            api_token = "test_token"
            base_url = "https://txline-dev.txodds.com"

            [risk]
            capital_usdc = 1000.0
            max_exposure_pct = 0.10
            yellow_threshold_pct = 0.70
            red_threshold_pct = 0.90
            circuit_breaker_pct = 0.20

            [quoting]
            base_spread = 0.02
            post_goal_mult = 3.0
            endgame_mult = 1.5
            quote_refresh_secs = 5
            offer_expiry_secs = 30
            divergence_threshold = 0.05
            divergence_mult = 2.0

            [web]
            port = 3000

            [taker]
            trade_probability = 0.15
            min_stake_usdc = 5.0
            max_stake_usdc = 50.0
            seed = 42
        "#;
        let config: Config = toml::from_str(toml).expect("config parse failed");
        assert_eq!(config.txline.jwt, "test_jwt");
        assert_eq!(config.txline.api_token, "test_token");
        assert!((config.risk.capital_usdc - 1000.0).abs() < 1e-9);
        assert!((config.risk.max_exposure_pct - 0.10).abs() < 1e-9);
        assert_eq!(config.web.port, 3000);
        assert!((config.taker.trade_probability - 0.15).abs() < 1e-9);
        assert_eq!(config.taker.seed, 42);
    }

    #[test]
    fn test_config_validation_rejects_unreachable_risk_thresholds() {
        let mut config: Config = toml::from_str(r#"
            [txline]
            jwt = "x"
            api_token = "x"
            base_url = "https://example.com"
            [risk]
            capital_usdc = 1000.0
            max_exposure_pct = 0.10
            yellow_threshold_pct = 0.70
            red_threshold_pct = 0.90
            circuit_breaker_pct = 0.05
            [quoting]
            base_spread = 0.02
            post_goal_mult = 3.0
            endgame_mult = 1.5
            quote_refresh_secs = 5
            offer_expiry_secs = 30
            divergence_threshold = 0.05
            divergence_mult = 2.0
            [web]
            port = 3000
            [taker]
            trade_probability = 0.1
            min_stake_usdc = 1.0
            max_stake_usdc = 2.0
            seed = 1
        "#).unwrap();
        assert!(config.validate().is_err());
        config.risk.circuit_breaker_pct = 0.20;
        assert!(config.validate().is_ok());
    }
}
