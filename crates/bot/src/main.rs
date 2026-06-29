mod config;
mod error;
mod recorder;
mod txline;

use clap::Parser;
use config::Config;
use futures_util::StreamExt;
use std::sync::Arc;
use txline::TxLineClient;

#[derive(Parser)]
#[command(name = "bot", about = "World Cup in-play market maker")]
struct Args {
    /// Path to config file
    #[arg(short, long, default_value = "config.toml")]
    config: String,

    /// Record live SSE to this NDJSON file
    #[arg(long)]
    record: Option<String>,

    /// Replay a previously recorded NDJSON file
    #[arg(long)]
    replay: Option<String>,

    /// Replay speed multiplier (0.0 = no delay, 1.0 = real-time, 10.0 = 10×)
    #[arg(long, default_value = "1.0")]
    replay_speed: f64,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    let args = Args::parse();
    let cfg = Config::from_file(&args.config)?;
    tracing::info!("Bot starting with capital {} USDC", cfg.risk.capital_usdc);

    if let Some(replay_path) = args.replay {
        run_replay(&replay_path, args.replay_speed).await?;
        return Ok(());
    }

    if let Some(record_path) = args.record {
        run_record(&record_path, cfg).await?;
        return Ok(());
    }

    tracing::info!("No mode selected. Use --record <file> to record a match, or --replay <file> to replay.");
    Ok(())
}

async fn run_record(path: &str, cfg: Config) -> anyhow::Result<()> {
    let rec = recorder::Recorder::open(path)?;
    let client = Arc::new(TxLineClient::new(cfg.txline));

    tracing::info!("Recording odds + scores SSE to {path}. Press Ctrl-C to stop.");

    let odds_task = {
        let client = client.clone();
        let rec = rec.clone();
        tokio::spawn(async move {
            let mut stream = std::pin::pin!(client.odds_stream());
            while let Some(result) = stream.next().await {
                match result {
                    Ok(snap) => {
                        let raw = serde_json::json!({
                            "fixtureId": snap.fixture_id,
                            "ts": snap.timestamp,
                            "inRunning": snap.in_running,
                            "home_odds": snap.home_odds,
                            "draw_odds": snap.draw_odds,
                            "away_odds": snap.away_odds,
                        });
                        rec.record("odds", &raw);
                        tracing::debug!("odds: {} H:{:.2} D:{:.2} A:{:.2}",
                            snap.fixture_id, snap.home_odds, snap.draw_odds, snap.away_odds);
                    }
                    Err(e) => tracing::error!("odds error: {e}"),
                }
            }
        })
    };

    let scores_task = {
        let client = client.clone();
        let rec = rec.clone();
        tokio::spawn(async move {
            let mut stream = std::pin::pin!(client.scores_stream());
            while let Some(result) = stream.next().await {
                match result {
                    Ok(update) => {
                        let raw = serde_json::json!({
                            "fixtureId": update.fixture_id,
                            "timestamp": update.timestamp,
                            "action": format!("{:?}", update.action),
                            "home_goals": update.home_goals,
                            "away_goals": update.away_goals,
                            "minute": update.minute,
                        });
                        rec.record("scores", &raw);
                        tracing::info!("score: {} {}:{} min={}",
                            update.fixture_id, update.home_goals, update.away_goals, update.minute);
                    }
                    Err(e) => tracing::error!("scores error: {e}"),
                }
            }
        })
    };

    tokio::select! {
        _ = tokio::signal::ctrl_c() => tracing::info!("Recording stopped."),
        _ = odds_task => tracing::warn!("Odds task ended unexpectedly"),
        _ = scores_task => tracing::warn!("Scores task ended unexpectedly"),
    }

    Ok(())
}

async fn run_replay(path: &str, speed: f64) -> anyhow::Result<()> {
    tracing::info!("Replaying {path} at {speed}× speed...");
    let mut event_count = 0u64;
    recorder::replay(path, speed, |stream, data| {
        event_count += 1;
        tracing::info!("[{event_count}] stream={stream} data={data}");
    }).await?;
    tracing::info!("Replay complete: {event_count} events");
    Ok(())
}
