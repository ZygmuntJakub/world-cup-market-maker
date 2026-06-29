use serde::Deserialize;

#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    pub txline: TxLineConfig,
    pub solana: SolanaConfig,
    pub risk: RiskConfig,
    pub quoting: QuotingConfig,
    pub web: WebConfig,
}

#[derive(Debug, Deserialize, Clone)]
pub struct TxLineConfig {
    pub jwt: String,
    pub api_token: String,
    pub base_url: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct SolanaConfig {
    pub keypair_path: String,
    pub rpc_url: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct RiskConfig {
    pub capital_usdc: f64,
    pub max_exposure_pct: f64,
    pub yellow_threshold_pct: f64,
    pub red_threshold_pct: f64,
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
}

#[derive(Debug, Deserialize, Clone)]
pub struct WebConfig {
    pub port: u16,
}

impl Config {
    pub fn from_file(path: &str) -> Result<Self, crate::error::BotError> {
        let contents = std::fs::read_to_string(path)
            .map_err(|e| crate::error::BotError::Config(e.to_string()))?;
        toml::from_str(&contents)
            .map_err(|e| crate::error::BotError::Config(e.to_string()))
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

            [solana]
            keypair_path = "/tmp/test-keypair.json"
            rpc_url = "https://api.devnet.solana.com"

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
        "#;
        let config: Config = toml::from_str(toml).expect("config parse failed");
        assert_eq!(config.txline.jwt, "test_jwt");
        assert_eq!(config.txline.api_token, "test_token");
        assert!((config.risk.capital_usdc - 1000.0).abs() < 1e-9);
        assert!((config.risk.max_exposure_pct - 0.10).abs() < 1e-9);
        assert_eq!(config.web.port, 3000);
    }
}
