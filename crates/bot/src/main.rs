mod api;
mod config;
mod engine;
mod error;
mod executor;
mod model;
mod notary;
mod position;
mod quoting;
mod polymarket;
mod recorder;
mod solana;
mod taker;
mod txline;

use clap::Parser;
use config::Config;
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex, RwLock};

#[derive(Parser)]
#[command(name = "bot", about = "World Cup in-play market maker")]
struct Args {
    #[arg(short, long, default_value = "config.toml")]
    config: String,

    /// Run the live market-making loop: TxLINE SSE → model → quoting → positions.
    #[arg(long)]
    run: bool,

    /// Record live SSE — saves one NDJSON file per fixture in this directory
    #[arg(long)]
    record: Option<String>,

    /// Replay a single recorded NDJSON file through the market-making engine
    #[arg(long)]
    replay: Option<String>,

    /// Replay speed (0.0 = no delay, 1.0 = real-time, 10.0 = 10×)
    #[arg(long, default_value = "1.0")]
    replay_speed: f64,

    /// Skip the pre-match portion of a replay: everything before the first
    /// in-play event is fed through instantly, pacing starts at kickoff.
    #[arg(long)]
    skip_prematch: bool,

    /// Directory of recorded Polymarket analytics samples to interleave
    /// into a replay by timestamp, so venue-shock behavior reproduces
    /// exactly. Ignored if the directory has no samples for the fixture.
    #[arg(long, default_value = "recordings/analytics")]
    pm_samples: String,

    /// Tail a live --record directory (like `tail -f` across all its NDJSON
    /// files) and feed new lines into the engine. Lets a live bot run
    /// alongside a recorder process without opening its own TxLINE SSE
    /// connections — useful when TxLINE limits concurrent streams per
    /// source IP and a recorder already holds the odds/scores connections.
    #[arg(long)]
    tail: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Default to info so operational lines (settlements, label refreshes,
    // "Done — N events replayed") are visible without setting RUST_LOG.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let cfg = Config::from_file(&args.config)?;
    if cfg.execution.enabled && !cfg.execution.dry_run {
        anyhow::bail!(
            "live Polymarket execution is unavailable: shadow gate, reconciliation, and geographic eligibility must pass first"
        );
    }
    if cfg.execution.enabled {
        tracing::warn!(
            "Polymarket execution policy is dry-run only; use scripts/sniper/live_scan.py for shadow attempts"
        );
    }
    tracing::info!("Bot starting — capital {} USDC", cfg.risk.capital_usdc);

    if let Some(replay_path) = args.replay {
        run_replay(&replay_path, args.replay_speed, args.skip_prematch, &args.pm_samples, cfg).await?;
        return Ok(());
    }

    if let Some(dir) = args.record {
        run_record(&dir, cfg).await?;
        return Ok(());
    }

    if args.run {
        run_live(cfg).await?;
        return Ok(());
    }

    if let Some(dir) = args.tail {
        run_tail(&dir, cfg).await?;
        return Ok(());
    }

    tracing::info!("No mode selected. Use --run, --record <dir>, --replay <file>, or --tail <dir>.");
    Ok(())
}

// ── Fixture labels ────────────────────────────────────────────────────────────

/// Fetches the fixtures snapshot: FixtureId → "Team1_vs_Team2" labels for
/// display, plus the metadata (home/away names, kickoff time) the
/// Polymarket resolver needs. Never fails the caller — empty maps on error.
async fn fetch_fixture_snapshot(
    cfg: &config::TxLineConfig,
) -> (HashMap<i64, String>, HashMap<i64, polymarket::FixtureMeta>) {
    let http = reqwest::Client::new();
    let resp = match http.get(format!("{}/api/fixtures/snapshot", cfg.base_url))
        .header("Authorization", format!("Bearer {}", cfg.jwt))
        .header("X-Api-Token", &cfg.api_token)
        .send().await
    {
        Err(e) => { tracing::warn!("fixtures fetch failed: {e}"); return Default::default() }
        Ok(resp) => resp,
    };
    let text = resp.text().await.unwrap_or_default();
    let arr = match serde_json::from_str::<Vec<serde_json::Value>>(&text) {
        Err(e) => { tracing::warn!("fixtures parse failed: {e}"); return Default::default() }
        Ok(arr) => arr,
    };

    let mut labels = HashMap::new();
    let mut meta = HashMap::new();
    for f in &arr {
        let Some(id) = f["FixtureId"].as_i64() else { continue };
        let (Some(p1), Some(p2)) = (f["Participant1"].as_str(), f["Participant2"].as_str()) else { continue };
        labels.insert(id, format!("{}_vs_{}", p1.replace(' ', "_"), p2.replace(' ', "_")));
        if let Some(start_ms) = f["StartTime"].as_i64() {
            // Participant1 is usually the home side; trust the flag when present.
            let p1_home = f["Participant1IsHome"].as_bool().unwrap_or(true);
            let (home, away) = if p1_home { (p1, p2) } else { (p2, p1) };
            meta.insert(id, polymarket::FixtureMeta {
                home: home.to_string(),
                away: away.to_string(),
                start_ms,
            });
        }
    }
    tracing::info!("Loaded {} fixture labels", labels.len());
    (labels, meta)
}

async fn fetch_fixture_labels(cfg: &config::TxLineConfig) -> HashMap<i64, String> {
    fetch_fixture_snapshot(cfg).await.0
}

/// Recovers FixtureId → label from `--record`'s own filenames
/// (`<id>_<label>.ndjson`) — the recorder resolved these once at file
/// creation time, so this covers matches the live snapshot has since
/// forgotten about. Never fails — returns an empty map on any I/O error.
fn labels_from_recordings_dir(dir: &str) -> HashMap<i64, String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return HashMap::new() };
    entries.flatten()
        .filter_map(|entry| label_from_recording_path(&entry.path()))
        .collect()
}

/// Parses one `<id>_<label>.ndjson` recording path into (FixtureId, label).
fn label_from_recording_path(path: &std::path::Path) -> Option<(i64, String)> {
    if path.extension().and_then(|e| e.to_str()) != Some("ndjson") { return None; }
    let stem = path.file_stem()?.to_str()?;
    let (id_str, label) = stem.split_once('_')?;
    let fixture_id = id_str.parse::<i64>().ok()?;
    // `<id>_fixture_<id>.ndjson` means the recorder couldn't resolve a
    // name at creation time — that's not a name, and read_dir order must
    // not let it shadow a properly named file for the same fixture.
    if label == format!("fixture_{fixture_id}") { return None; }
    Some((fixture_id, label.to_string()))
}

/// How often the label map is re-resolved against the live snapshot. New
/// knockout fixtures show up in the odds feed before the snapshot knows
/// their team names, so a one-shot fetch at startup goes stale.
const LABEL_REFRESH_SECS: u64 = 300;

/// Periodically re-resolves fixture labels: live snapshot, plus recording
/// filenames when tailing a `--record` directory. Fresh names win; fixtures
/// the snapshot has since forgotten keep their existing label. When a meta
/// map is given, it's refreshed from the same snapshot call.
fn spawn_label_refresh(
    labels: api::SharedLabels,
    txline_cfg: config::TxLineConfig,
    recordings_dir: Option<String>,
    meta: Option<polymarket::SharedFixtureMeta>,
) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(LABEL_REFRESH_SECS));
        ticker.tick().await; // first tick fires immediately; startup already fetched
        loop {
            ticker.tick().await;
            let mut fresh = recordings_dir.as_deref()
                .map(labels_from_recordings_dir)
                .unwrap_or_default();
            let (snapshot_labels, snapshot_meta) = fetch_fixture_snapshot(&txline_cfg).await;
            fresh.extend(snapshot_labels);
            if !fresh.is_empty() {
                labels.write().unwrap().extend(fresh);
            }
            if let Some(meta) = &meta {
                if !snapshot_meta.is_empty() {
                    meta.write().unwrap().extend(snapshot_meta);
                }
            }
        }
    });
}

// ── Polymarket divergence radar ───────────────────────────────────────────────

/// How long before kickoff a fixture becomes worth polling, and how long
/// after it stops being (covers extra time + penalties).
const POLY_PRE_WINDOW_MS: i64 = 48 * 3_600_000;
const POLY_POST_WINDOW_MS: i64 = 5 * 3_600_000;
/// Re-attempt market resolution for unresolved fixtures this often.
const POLY_RERESOLVE_SECS: u64 = 600;
/// Base poller tick — the fastest (post-goal burst) cadence.
const POLY_TICK_SECS: u64 = 2;
/// Post-goal burst window: sample every tick, because venue convergence in
/// the minutes after a goal is exactly what markout analysis measures.
const POLY_GOAL_BURST_MS: u64 = 180_000;
/// In-play (no recent goal): every 3rd tick (~6s). Pre-match: every 15th (~30s).
const POLY_INPLAY_EVERY: u64 = 3;
const POLY_PREMATCH_EVERY: u64 = 15;

/// Polls Polymarket CLOB midpoints for every fixture near or in play and
/// feeds them to the engine — the live-venue benchmark next to our fair
/// value. Read-only market data; no wallet, no orders.
fn spawn_polymarket_poller(
    engine: Arc<RwLock<engine::Engine>>,
    meta: polymarket::SharedFixtureMeta,
    cfg: config::PolymarketConfig,
) {
    if !cfg.enabled {
        tracing::info!("Polymarket polling disabled in config.");
        return;
    }
    tokio::spawn(async move {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .expect("reqwest client");
        // fixture → Some(resolved market) | None (tried, not found yet)
        let mut resolved: HashMap<i64, Option<polymarket::PolyMarketRef>> = HashMap::new();
        let mut last_attempt: HashMap<i64, std::time::Instant> = HashMap::new();
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(POLY_TICK_SECS));
        let mut tick: u64 = 0;

        loop {
            ticker.tick().await;
            tick += 1;
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default().as_millis() as i64;

            // Fixtures worth polling this tick. Cadence is adaptive: a
            // post-goal burst samples every tick (the venue-convergence
            // window markout analysis measures), in-play is ~6s, and
            // pre-match ~30s.
            let candidates: Vec<(i64, polymarket::FixtureMeta)> = {
                let eng = engine.read().unwrap();
                let meta = meta.read().unwrap();
                eng.fixture_ids()
                    .filter(|fid| !eng.is_finished(**fid))
                    .filter_map(|fid| meta.get(fid).map(|m| (*fid, m.clone())))
                    .filter(|(_, m)| {
                        now_ms > m.start_ms - POLY_PRE_WINDOW_MS
                            && now_ms < m.start_ms + POLY_POST_WINDOW_MS
                    })
                    .filter(|(fid, _)| {
                        if !eng.is_in_running(*fid) {
                            return tick % POLY_PREMATCH_EVERY == 0;
                        }
                        let since_goal = (now_ms as u64).saturating_sub(eng.last_goal_ms(*fid));
                        if eng.last_goal_ms(*fid) > 0 && since_goal < POLY_GOAL_BURST_MS {
                            true // burst: every tick
                        } else {
                            tick % POLY_INPLAY_EVERY == 0
                        }
                    })
                    .collect()
            };

            for (fid, m) in candidates {
                if !resolved.contains_key(&fid)
                    || (resolved[&fid].is_none()
                        && last_attempt.get(&fid).is_none_or(|t| {
                            t.elapsed().as_secs() >= POLY_RERESOLVE_SECS
                        }))
                {
                    last_attempt.insert(fid, std::time::Instant::now());
                    match polymarket::resolve_market(&http, &cfg.gamma_url, &m.home, &m.away, m.start_ms).await {
                        Ok(Some(market)) => {
                            tracing::info!(
                                "Polymarket market resolved for {} vs {}: {}",
                                m.home, m.away, market.slug
                            );
                            resolved.insert(fid, Some(market));
                        }
                        Ok(None) => {
                            tracing::debug!("no Polymarket market for {} vs {}", m.home, m.away);
                            resolved.insert(fid, None);
                        }
                        Err(e) => tracing::debug!("polymarket resolve failed: {e}"),
                    }
                }

                if let Some(Some(market)) = resolved.get(&fid) {
                    match polymarket::fetch_prices(&http, &cfg.clob_url, market).await {
                        Ok(prices) => {
                            let sample = {
                                let mut eng = engine.write().unwrap();
                                eng.set_polymarket(fid, prices);
                                // Joined record of both venues at this
                                // instant — the markout-analysis dataset;
                                // venue prices can't be re-fetched later.
                                eng.match_state(fid).map(|state| polymarket::AnalyticsSample {
                                    ts_ms: prices.sampled_at_ms,
                                    fixture_id: fid,
                                    minute: state.minute(),
                                    score: (state.home_goals, state.away_goals),
                                    in_running: eng.is_in_running(fid),
                                    fair: eng.fair_value(fid).map(|f| [f.home_win, f.draw, f.away_win]),
                                    half_spread: eng.quote(fid)
                                        .filter(|q| !q.skip)
                                        .map(|q| q.half_spread),
                                    pm: [prices.home, prices.draw, prices.away],
                                    pm_top: prices.tops,
                                })
                            };
                            if !cfg.samples_dir.is_empty() {
                                if let Some(sample) = sample {
                                    if let Err(e) = polymarket::append_sample(&cfg.samples_dir, &sample) {
                                        tracing::warn!("analytics sample write failed: {e}");
                                    }
                                }
                            }
                        }
                        Err(e) => tracing::debug!("polymarket prices failed for {fid}: {e}"),
                    }
                }
            }
        }
    });
}

// ── On-chain settlement verification ─────────────────────────────────────────

/// How a single verification attempt failed.
enum VerifyFail {
    /// The on-chain data disagrees with the score we settled at — loud alarm.
    Mismatch(String),
    /// RPC/API hiccup — retry later.
    Transient(String),
}

/// Proves both final-score stats (home/away goals) of a settlement against
/// the Merkle root TxODDS anchored on Solana. Read-only simulation; no
/// wallet, no fees. Returns the slot the checks were evaluated at.
async fn verify_settlement_once(
    http: &reqwest::Client,
    txline_cfg: &config::TxLineConfig,
    solana_cfg: &config::SolanaConfig,
    s: &engine::SettlementToVerify,
) -> Result<u64, VerifyFail> {
    let mut slot = 0;
    for (stat_key, expected) in [(1u32, s.home_goals as i32), (2u32, s.away_goals as i32)] {
        let v = txline::fetch_stat_validation(http, txline_cfg, s.fixture_id, s.seq, stat_key)
            .await
            .map_err(|e| VerifyFail::Transient(e.to_string()))?;
        let check = solana::simulate_validate_stat(http, solana_cfg, &v, expected)
            .await
            .map_err(|e| VerifyFail::Transient(e.to_string()))?;
        if !check.valid {
            return Err(VerifyFail::Mismatch(format!(
                "on-chain stat {stat_key} disagrees with settled value {expected}"
            )));
        }
        slot = check.slot;
    }
    Ok(slot)
}

const VERIFY_POLL_SECS: u64 = 20;
/// A full-state rebuild verifies ~20 fixtures in a burst and public RPCs
/// rate-limit it — transient failures must be retried patiently (30
/// attempts × 20s ≈ 10 minutes) rather than marked failed forever.
const VERIFY_MAX_ATTEMPTS: u32 = 30;

/// Background auditor: drains settlements the engine queues on
/// `game_finalised` and verifies each against Solana. Never gates trading —
/// settlement is already done; this attaches (or loudly denies) the
/// cryptographic audit badge.
fn spawn_settlement_verifier(
    engine: Arc<RwLock<engine::Engine>>,
    txline_cfg: config::TxLineConfig,
    solana_cfg: config::SolanaConfig,
) {
    if !solana_cfg.enabled {
        tracing::info!("On-chain settlement verification disabled in config.");
        return;
    }
    tokio::spawn(async move {
        let http = reqwest::Client::new();
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(VERIFY_POLL_SECS));
        loop {
            ticker.tick().await;
            let pending = engine.write().unwrap().take_pending_verifications();
            for mut p in pending {
                match verify_settlement_once(&http, &txline_cfg, &solana_cfg, &p).await {
                    Ok(slot) => {
                        tracing::info!(
                            "Fixture {} settlement VERIFIED on-chain ({}-{}, slot {slot})",
                            p.fixture_id, p.home_goals, p.away_goals
                        );
                        engine.write().unwrap().set_verification(
                            p.fixture_id,
                            engine::VerificationStatus::Verified { slot },
                        );
                    }
                    Err(VerifyFail::Mismatch(reason)) => {
                        tracing::error!(
                            "Fixture {} settlement FAILED on-chain verification: {reason}",
                            p.fixture_id
                        );
                        engine.write().unwrap().set_verification(
                            p.fixture_id,
                            engine::VerificationStatus::Failed { reason },
                        );
                    }
                    Err(VerifyFail::Transient(e)) => {
                        p.attempts += 1;
                        if p.attempts >= VERIFY_MAX_ATTEMPTS {
                            tracing::warn!(
                                "Fixture {} verification gave up after {} attempts: {e}",
                                p.fixture_id, p.attempts
                            );
                            engine.write().unwrap().set_verification(
                                p.fixture_id,
                                engine::VerificationStatus::Failed {
                                    reason: format!("unreachable after {} attempts: {e}", p.attempts),
                                },
                            );
                        } else {
                            tracing::debug!(
                                "Fixture {} verification attempt {} failed transiently: {e}",
                                p.fixture_id, p.attempts
                            );
                            engine.write().unwrap().requeue_verification(p);
                        }
                    }
                }
            }
        }
    });
}

// ── Dashboard ─────────────────────────────────────────────────────────────────

fn print_dashboard(engine: &engine::Engine, labels: &HashMap<i64, String>) {
    let mut ids: Vec<i64> = engine.fixture_ids().copied().collect();
    ids.sort();

    println!("\n════════════════════════════════════════════════════════════");
    for fid in ids {
        let Some(quote) = engine.quote(fid) else { continue };
        if quote.skip { continue; }

        let label = labels.get(&fid).cloned().unwrap_or_else(|| format!("fixture_{fid}"));
        let (minute, score_str, phase) = match engine.match_state(fid) {
            Some(s) => (s.minute(), format!("{}-{}", s.home_goals, s.away_goals), format!("{:?}", s.phase)),
            None => (0, "?-?".to_string(), "?".to_string()),
        };
        println!("{label}  [{minute}' {score_str} {phase}]");

        print_leg("HOME    ", &quote.home);
        print_leg("DRAW    ", &quote.draw);
        print_leg("AWAY    ", &quote.away);
        print_leg("OVER2.5 ", &quote.over_25);
        print_leg("UNDER2.5", &quote.under_25);

        println!(
            "  spread={:.1}%  (entropy={:.2} danger={:.2} phase={:.2} divergence={:.2})",
            quote.half_spread * 200.0,
            quote.multipliers.entropy, quote.multipliers.danger,
            quote.multipliers.phase, quote.multipliers.divergence,
        );

        if let Some(book) = engine.book(fid) {
            println!(
                "  exposure={:.1}%  max_loss={:.2} USDC  realized_pnl={:.2} USDC",
                engine.positions().exposure_pct() * 100.0,
                book.max_loss(),
                engine.positions().realized_pnl,
            );
        }
    }
}

fn print_leg(name: &str, leg: &quoting::LegQuote) {
    println!(
        "  {name}  fair={:.3}  bid={:.3}/{:.2}  ask={:.3}/{:.2}",
        leg.fair_prob, leg.bid_prob, leg.bid_odds, leg.ask_prob, leg.ask_odds,
    );
}

/// Gives the simulated taker a chance to trade against the current quote for
/// `fixture_id`, applies the fill through the engine's risk gate, and prints
/// the outcome. Called once per market event so live and replay behave the
/// same way — no wall-clock-driven ticking involved.
fn maybe_taker_trade(
    engine: &mut engine::Engine,
    taker: &mut taker::Taker,
    fixture_id: i64,
    timestamp_ms: u64,
    labels: &HashMap<i64, String>,
) {
    let Some(fill) = taker.maybe_trade(engine, fixture_id, timestamp_ms) else { return };
    let accepted = engine.try_apply_fill(&fill);
    let label = labels.get(&fixture_id).cloned().unwrap_or_else(|| format!("fixture_{fixture_id}"));
    let verb = if accepted { "FILLED  " } else { "REJECTED" };
    println!(
        "  [TAKER {verb}] {label}  {:?} {:?}  stake={:.2} USDC @ prob={:.3}",
        fill.leg, fill.direction, fill.stake, fill.probability,
    );
}

// ── API server ────────────────────────────────────────────────────────────────

async fn spawn_api_server(state: api::AppState, port: u16) {
    let app = api::router(state);
    let addr = format!("0.0.0.0:{port}");
    match tokio::net::TcpListener::bind(&addr).await {
        Ok(listener) => {
            tracing::info!("API listening on http://{addr}  (/health /fixtures /fixtures/:id /positions)");
            if let Err(e) = axum::serve(listener, app).await {
                tracing::error!("API server error: {e}");
            }
        }
        Err(e) => tracing::error!("Failed to bind API on {addr}: {e}"),
    }
}

// ── Live ──────────────────────────────────────────────────────────────────────

enum Event {
    Odds(txline::OddsSnapshot),
    Score(txline::ScoreUpdate),
}

async fn run_live(cfg: Config) -> anyhow::Result<()> {
    let (initial_labels, initial_meta) = fetch_fixture_snapshot(&cfg.txline).await;
    let labels: api::SharedLabels = Arc::new(RwLock::new(initial_labels));
    let meta: polymarket::SharedFixtureMeta = Arc::new(RwLock::new(initial_meta));
    spawn_label_refresh(labels.clone(), cfg.txline.clone(), None, Some(meta.clone()));
    let client = txline::TxLineClient::new(cfg.txline.clone());

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();

    {
        let client = client.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            let stream = client.odds_stream();
            futures_util::pin_mut!(stream);
            while let Some(item) = stream.next().await {
                match item {
                    Ok(odds) => { let _ = tx.send(Event::Odds(odds)); }
                    Err(e) => tracing::warn!("odds stream error: {e}"),
                }
            }
        });
    }
    {
        let client = client.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            let stream = client.scores_stream();
            futures_util::pin_mut!(stream);
            while let Some(update) = stream.next().await {
                let _ = tx.send(Event::Score(update));
            }
        });
    }
    drop(tx);

    let engine = Arc::new(RwLock::new(engine::Engine::new(cfg.quoting.clone(), cfg.risk.clone())));
    let mut taker = taker::Taker::new(cfg.taker.clone());
    let mut ticker = tokio::time::interval(
        std::time::Duration::from_secs(cfg.quoting.quote_refresh_secs.max(1))
    );

    {
        let state = api::AppState::new(engine.clone(), labels.clone());
        tokio::spawn(api::broadcast_loop(state.clone()));
        let port = cfg.web.port;
        tokio::spawn(async move { spawn_api_server(state, port).await; });
    }
    spawn_settlement_verifier(engine.clone(), cfg.txline.clone(), cfg.solana.clone());
    spawn_polymarket_poller(engine.clone(), meta.clone(), cfg.polymarket.clone());

    tracing::info!("Live loop started — Ctrl-C to stop.");
    loop {
        tokio::select! {
            maybe_event = rx.recv() => {
                match maybe_event {
                    Some(Event::Odds(o)) => {
                        let mut eng = engine.write().unwrap();
                        eng.on_odds(&o);
                        maybe_taker_trade(&mut eng, &mut taker, o.fixture_id, o.timestamp_ms, &labels.read().unwrap());
                    }
                    Some(Event::Score(s)) => {
                        let mut eng = engine.write().unwrap();
                        eng.on_score(&s);
                        maybe_taker_trade(&mut eng, &mut taker, s.fixture_id, s.timestamp_ms, &labels.read().unwrap());
                    }
                    None => { tracing::warn!("event channel closed"); break; }
                }
            }
            _ = ticker.tick() => {
                let eng = engine.read().unwrap();
                print_dashboard(&eng, &labels.read().unwrap());
            }
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("Shutting down.");
                break;
            }
        }
    }
    Ok(())
}

// ── Record ────────────────────────────────────────────────────────────────────

/// How long an SSE connection may sit idle before we treat it as dead and
/// force a reconnect. A stalled connection can stay `ESTAB` at the TCP level
/// while delivering nothing for hours, with no error and no clean EOF — seen
/// live 2026-07-08 (~19h undetected, both odds and scores streams). Plain
/// `.next()` never returns in that case, so a hard idle deadline is the only
/// way to notice and recover.
const SSE_IDLE_TIMEOUT_SECS: u64 = 60;

/// Connects to one TxLINE SSE endpoint and forwards each event to `write`,
/// reconnecting on connect error, clean stream end, read error, or idle
/// timeout (see `SSE_IDLE_TIMEOUT_SECS`).
async fn run_sse_loop<F: Fn(&'static str, String)>(
    http: &reqwest::Client,
    url: &str,
    jwt: &str,
    token: &str,
    stream_name: &'static str,
    write: &F,
) {
    loop {
        match http.get(url)
            .header("Authorization", format!("Bearer {jwt}"))
            .header("X-Api-Token", token)
            .header("Accept", "text/event-stream")
            .header("Cache-Control", "no-cache")
            .send().await
        {
            Err(e) => {
                tracing::error!("{stream_name} connect: {e}");
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
            Ok(resp) => {
                let mut sse = resp.bytes_stream().eventsource();
                loop {
                    let next = tokio::time::timeout(
                        std::time::Duration::from_secs(SSE_IDLE_TIMEOUT_SECS),
                        sse.next(),
                    ).await;
                    match next {
                        Ok(Some(Ok(e))) if !e.data.is_empty() && e.data != ":" => write(stream_name, e.data),
                        Ok(Some(Err(e))) => { tracing::warn!("{stream_name} SSE: {e}"); break; }
                        Ok(None) => break, // clean stream end
                        Ok(_) => {}
                        Err(_) => {
                            tracing::warn!(
                                "{stream_name} SSE: no data for {SSE_IDLE_TIMEOUT_SECS}s — reconnecting"
                            );
                            break;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }
    }
}

async fn run_record(dir: &str, cfg: Config) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;

    let http = reqwest::Client::new();
    let base = cfg.txline.base_url.clone();
    let jwt = cfg.txline.jwt.clone();
    let token = cfg.txline.api_token.clone();

    let labels: api::SharedLabels =
        Arc::new(RwLock::new(fetch_fixture_labels(&cfg.txline).await));

    // FixtureId → (label the file was created under, open file). The label
    // is kept so a later refresh can spot files created under a placeholder
    // name and retire them once the real team names are known.
    type FileMap = Arc<Mutex<HashMap<i64, (String, std::fs::File)>>>;
    let files: FileMap = Arc::new(Mutex::new(HashMap::new()));
    let dir = dir.to_string();

    // New fixtures appear in the SSE feeds before the snapshot knows their
    // team names, so their file opens as `<id>_fixture_<id>.ndjson`. Keep
    // re-resolving; once a placeholder fixture gets a real name, drop its
    // open handle so the next event starts a properly named file (both
    // files stay valid — `--tail` merges them by FixtureId).
    {
        let labels = labels.clone();
        let files = files.clone();
        let txline_cfg = cfg.txline.clone();
        tokio::spawn(async move {
            let mut ticker =
                tokio::time::interval(std::time::Duration::from_secs(LABEL_REFRESH_SECS));
            ticker.tick().await; // first tick is immediate; startup already fetched
            loop {
                ticker.tick().await;
                let fresh = fetch_fixture_labels(&txline_cfg).await;
                if fresh.is_empty() { continue; }
                labels.write().unwrap().extend(fresh);
                let labels = labels.read().unwrap();
                files.lock().unwrap().retain(|fid, (created_as, _)| {
                    let resolved = *created_as == format!("fixture_{fid}")
                        && labels.get(fid).is_some_and(|l| l != created_as);
                    if resolved {
                        tracing::info!(
                            "Fixture {fid} resolved to {} — retiring placeholder file",
                            labels[fid]
                        );
                    }
                    !resolved
                });
            }
        });
    }

    // Closure: write one raw SSE event to the right per-fixture file
    let write_event = {
        let files = files.clone();
        let labels = labels.clone();
        let dir = dir.clone();
        Arc::new(move |stream: &'static str, data: String| {
            let fid: i64 = match serde_json::from_str::<serde_json::Value>(&data) {
                Ok(v) => v["FixtureId"].as_i64().unwrap_or(0),
                Err(_) => return,
            };
            if fid == 0 { return; }

            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default().as_millis();

            let line = format!("{{\"stream\":\"{stream}\",\"ts\":{ts},\"data\":{data}}}\n");

            let mut map = files.lock().unwrap();
            let (_, file) = map.entry(fid).or_insert_with(|| {
                let label = labels.read().unwrap().get(&fid)
                    .cloned()
                    .unwrap_or_else(|| format!("fixture_{fid}"));
                let path = format!("{dir}/{fid}_{label}.ndjson");
                tracing::info!("Opening {path}");
                let file = std::fs::OpenOptions::new()
                    .create(true).append(true)
                    .open(&path)
                    .expect("failed to open recording file");
                (label, file)
            });
            let _ = file.write_all(line.as_bytes());
        })
    };

    tracing::info!("Recording to {dir}/<id>_<teams>.ndjson — Ctrl-C to stop.");

    let odds_task = {
        let http = http.clone();
        let base = base.clone();
        let jwt = jwt.clone();
        let token = token.clone();
        let write = write_event.clone();
        tokio::spawn(async move {
            let url = format!("{base}/api/odds/stream");
            run_sse_loop(&http, &url, &jwt, &token, "odds", write.as_ref()).await;
        })
    };

    let scores_task = {
        let write = write_event.clone();
        tokio::spawn(async move {
            let url = format!("{base}/api/scores/stream");
            run_sse_loop(&http, &url, &jwt, &token, "scores", write.as_ref()).await;
        })
    };

    tokio::select! {
        _ = tokio::signal::ctrl_c() => tracing::info!("Recording stopped."),
        _ = odds_task => tracing::warn!("Odds task ended"),
        _ = scores_task => tracing::warn!("Scores task ended"),
    }

    Ok(())
}

// ── Shared NDJSON event dispatch (replay + tail) ────────────────────────────────

/// Parses one recorded NDJSON event (`{"stream":..,"data":..}`) and feeds it
/// into the engine + taker. Shared by `--replay` and `--tail`.
fn process_ndjson_event(
    stream: &str,
    data: serde_json::Value,
    engine: &mut engine::Engine,
    taker: &mut taker::Taker,
    labels: &HashMap<i64, String>,
) {
    match stream {
        "odds" => {
            if let Ok(raw) = serde_json::from_value::<txline::RawOddsEvent>(data) {
                if raw.is_full_match_1x2() {
                    if let Ok(snap) = txline::OddsSnapshot::from_raw(&raw) {
                        engine.on_odds(&snap);
                        maybe_taker_trade(engine, taker, snap.fixture_id, snap.timestamp_ms, labels);
                    }
                }
            }
        }
        "scores" => {
            if let Ok(raw) = serde_json::from_value::<txline::RawScoreEvent>(data) {
                let update = txline::ScoreUpdate::from_raw(&raw);
                engine.on_score(&update);
                maybe_taker_trade(engine, taker, update.fixture_id, update.timestamp_ms, labels);
            }
        }
        // A recorded Polymarket analytics sample (see polymarket.rs) fed
        // back through the event stream — drives the venue-shock trigger
        // identically in live tail, rebuild, and replay.
        "polymarket" => {
            let (Some(fid), Some(ts)) = (data["fixture_id"].as_i64(), data["ts_ms"].as_u64()) else { return };
            let pm_arr = &data["pm"];
            let (Some(h), Some(d), Some(a)) =
                (pm_arr[0].as_f64(), pm_arr[1].as_f64(), pm_arr[2].as_f64()) else { return };
            let spread_of = |i: usize| -> Option<f64> {
                let t = &data["pm_top"][i];
                Some(t["ask"].as_f64()? - t["bid"].as_f64()?)
            };
            let top_of = |i: usize| -> Option<polymarket::TopOfBook> {
                let t = &data["pm_top"][i];
                Some(polymarket::TopOfBook {
                    bid: t["bid"].as_f64()?, ask: t["ask"].as_f64()?,
                    bid_size: t["bid_size"].as_f64()?, ask_size: t["ask_size"].as_f64()?,
                })
            };
            engine.on_pm_sample(fid, ts, [h, d, a], [spread_of(0), spread_of(1), spread_of(2)]);
            // Keep the display panel in sync too — this is what lets a
            // replayed demo show venue prices without a live poller.
            engine.set_polymarket(fid, polymarket::PolyPrices {
                home: h, draw: d, away: a,
                sampled_at_ms: ts,
                tops: [top_of(0), top_of(1), top_of(2)],
            });
        }
        _ => {}
    }
}

// ── Replay ────────────────────────────────────────────────────────────────────

/// Merges a fixture's recorded Polymarket analytics samples into its
/// recording, by timestamp, as `{"stream":"polymarket",...}` lines — so a
/// replay drives the venue-shock trigger through the identical event
/// sequence the live run saw. Returns the merged temp file's path, or None
/// when there's nothing to merge for this fixture.
fn merge_pm_samples_for_replay(
    recording_path: &str,
    samples_dir: &str,
) -> anyhow::Result<Option<std::path::PathBuf>> {
    use std::io::Write as _;

    let stem = std::path::Path::new(recording_path)
        .file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let Some(fid) = stem.split('_').next().and_then(|p| p.parse::<i64>().ok()) else {
        return Ok(None);
    };
    let needle = format!("\"fixture_id\":{fid}");

    // (ts, line) for the fixture's samples, wrapped in the stream envelope.
    let mut sample_lines: Vec<(u64, String)> = Vec::new();
    let Ok(entries) = std::fs::read_dir(samples_dir) else { return Ok(None) };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("ndjson") { continue; }
        let Ok(text) = std::fs::read_to_string(&p) else { continue };
        for line in text.lines() {
            if !line.contains(&needle) { continue; }
            let Ok(obj) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            if obj["fixture_id"].as_i64() != Some(fid) { continue; }
            let Some(ts) = obj["ts_ms"].as_u64() else { continue };
            sample_lines.push((ts, format!(
                "{{\"stream\":\"polymarket\",\"ts\":{ts},\"data\":{obj}}}"
            )));
        }
    }
    if sample_lines.is_empty() {
        return Ok(None);
    }

    let recording = std::fs::read_to_string(recording_path)?;
    let mut merged: Vec<(u64, String)> = recording.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| {
            let ts = serde_json::from_str::<serde_json::Value>(l).ok()?["ts"].as_u64()?;
            Some((ts, l.to_string()))
        })
        .collect();
    let n_samples = sample_lines.len();
    merged.extend(sample_lines);
    merged.sort_by_key(|(ts, _)| *ts);

    let out_path = std::env::temp_dir().join(format!("replay-merged-{fid}.ndjson"));
    let mut out = std::fs::File::create(&out_path)?;
    for (_, line) in &merged {
        writeln!(out, "{line}")?;
    }
    tracing::info!(
        "Interleaved {n_samples} Polymarket samples into the replay (venue-shock enabled)"
    );
    Ok(Some(out_path))
}

/// Replays a recorded NDJSON file through the same engine used by `--run`,
/// so a demo can show live-looking quotes from a match that already ended.
async fn run_replay(path: &str, speed: f64, skip_prematch: bool, pm_samples: &str, cfg: Config) -> anyhow::Result<()> {
    tracing::info!("Replaying {path} at {speed}× speed...");

    // Venue-shock determinism: interleave the fixture's recorded Polymarket
    // samples so the replayed engine sees the exact event sequence the live
    // run did. Label/kickoff detection still use the original path.
    let merged = merge_pm_samples_for_replay(path, pm_samples)?;

    let skip_before_ts = if skip_prematch {
        let kickoff = recorder::find_kickoff_ts(path)?;
        match kickoff {
            Some(ts) => tracing::info!("Skipping pre-match — pacing starts at kickoff (ts {ts})"),
            None => tracing::warn!("--skip-prematch: no in-play event found; replaying everything unpaced"),
        }
        // A recording that never reaches kickoff has nothing worth pacing.
        Some(kickoff.unwrap_or(u64::MAX))
    } else {
        None
    };

    let engine = Arc::new(RwLock::new(engine::Engine::new(cfg.quoting.clone(), cfg.risk.clone())));
    let mut taker = taker::Taker::new(cfg.taker.clone());
    // The recording's own filename carries the team names the recorder
    // resolved when the match was live — the demo must not say "fixture_123".
    let labels: api::SharedLabels = Arc::new(RwLock::new(
        label_from_recording_path(std::path::Path::new(path)).into_iter().collect()
    ));

    {
        let state = api::AppState::new(engine.clone(), labels.clone());
        tokio::spawn(api::broadcast_loop(state.clone()));
        let port = cfg.web.port;
        tokio::spawn(async move { spawn_api_server(state, port).await; });
    }
    spawn_settlement_verifier(engine.clone(), cfg.txline.clone(), cfg.solana.clone());

    let mut n = 0u64;
    let mut since_print = 0u64;

    let feed_path = merged.as_ref()
        .and_then(|p| p.to_str())
        .unwrap_or(path)
        .to_string();
    recorder::replay(&feed_path, speed, skip_before_ts, |stream, data| {
        n += 1;
        {
            let mut eng = engine.write().unwrap();
            process_ndjson_event(&stream, data, &mut eng, &mut taker, &labels.read().unwrap());
        }
        since_print += 1;
        if since_print >= 20 {
            let eng = engine.read().unwrap();
            print_dashboard(&eng, &labels.read().unwrap());
            since_print = 0;
        }
    }).await?;

    {
        let eng = engine.read().unwrap();
        print_dashboard(&eng, &labels.read().unwrap());
    }
    tracing::info!("Done — {n} events replayed. API still serving on port {} — Ctrl-C to exit.", cfg.web.port);
    tokio::signal::ctrl_c().await?;
    Ok(())
}

// ── Tail ──────────────────────────────────────────────────────────────────────

const TAIL_POLL_MS: u64 = 1000;
/// How many poll ticks between persisting offsets to disk. Every tick would
/// mean a disk write per second forever; every-10th-tick bounds the replay
/// cost of a crash to ~10s of backlog while keeping I/O negligible.
const SAVE_OFFSETS_EVERY_N_TICKS: u64 = 10;
const TAIL_STATE_FILENAME: &str = ".tail-state.json";

/// Loads previously-saved byte offsets so a restart doesn't replay the
/// entire recording history from scratch — without this, catch-up time
/// grows every day of the tournament as the backlog accumulates, and we
/// redeploy often enough during active development that this dominates.
/// Positions are *not* persisted — cheap to rebuild from live fills within
/// seconds, and this is a demo taker simulator, not a ledger that needs
/// continuity across restarts. Match state (score/clock/phase) *is*
/// persisted separately — see `save_match_states` for why.
fn load_tail_offsets(dir: &str) -> HashMap<std::path::PathBuf, u64> {
    let path = std::path::Path::new(dir).join(TAIL_STATE_FILENAME);
    let Ok(text) = std::fs::read_to_string(&path) else { return HashMap::new() };
    let Ok(raw) = serde_json::from_str::<HashMap<String, u64>>(&text) else { return HashMap::new() };
    let loaded = raw.len();
    tracing::info!("Loaded {loaded} saved tail offsets from {}", path.display());
    raw.into_iter().map(|(k, v)| (std::path::PathBuf::from(k), v)).collect()
}

/// Writes offsets atomically (temp file + rename) so a crash mid-write never
/// leaves a corrupt state file — worst case we just fall back to offset 0
/// for whatever wasn't captured yet.
fn save_tail_offsets(dir: &str, offsets: &HashMap<std::path::PathBuf, u64>) {
    let path = std::path::Path::new(dir).join(TAIL_STATE_FILENAME);
    let tmp_path = path.with_extension("json.tmp");
    let raw: HashMap<String, u64> = offsets.iter()
        .map(|(k, v)| (k.to_string_lossy().to_string(), *v))
        .collect();
    let Ok(json) = serde_json::to_string(&raw) else { return };
    if std::fs::write(&tmp_path, json).is_ok() {
        let _ = std::fs::rename(&tmp_path, &path);
    }
}

const MATCH_STATE_FILENAME: &str = ".match-state.json";

#[derive(serde::Serialize, serde::Deserialize)]
struct MatchStateEntry {
    fixture_id: i64,
    match_state: model::MatchState,
    in_running: bool,
}

/// Loads the last known score/clock/phase per fixture. Persisting offsets
/// alone isn't enough: score events can be sparse (nothing happens during a
/// half-time break, say) while odds keep flowing, so after a fast restart a
/// fixture would otherwise sit at the engine's *default* match state (0-0,
/// kickoff) — wrong on the dashboard, and silently wrong for pricing too —
/// until the next score event happens to arrive, which might be minutes
/// away. Confirmed against a real match stuck at half-time.
fn load_match_states(dir: &str) -> Vec<(i64, model::MatchState, bool)> {
    let path = std::path::Path::new(dir).join(MATCH_STATE_FILENAME);
    let Ok(text) = std::fs::read_to_string(&path) else { return Vec::new() };
    let Ok(entries) = serde_json::from_str::<Vec<MatchStateEntry>>(&text) else { return Vec::new() };
    tracing::info!("Loaded {} saved match states from {}", entries.len(), path.display());
    entries.into_iter().map(|e| (e.fixture_id, e.match_state, e.in_running)).collect()
}

fn save_match_states(dir: &str, states: &[(i64, model::MatchState, bool)]) {
    let path = std::path::Path::new(dir).join(MATCH_STATE_FILENAME);
    let tmp_path = path.with_extension("json.tmp");
    let entries: Vec<MatchStateEntry> = states.iter()
        .map(|(fixture_id, match_state, in_running)| MatchStateEntry {
            fixture_id: *fixture_id, match_state: match_state.clone(), in_running: *in_running,
        })
        .collect();
    let Ok(json) = serde_json::to_string(&entries) else { return };
    if std::fs::write(&tmp_path, json).is_ok() {
        let _ = std::fs::rename(&tmp_path, &path);
    }
}

/// Watches a `--record` directory like `tail -f` across all its NDJSON files
/// and feeds new lines into the engine. Lets a live bot run alongside a
/// recorder process without opening its own TxLINE SSE connections — it
/// rides on whatever the recorder is already writing to disk. Useful when
/// TxLINE limits concurrent streams per source IP and a recorder already
/// holds the odds/scores connections for that IP.
async fn run_tail(dir: &str, cfg: Config) -> anyhow::Result<()> {
    tracing::info!("Tailing {dir} — Ctrl-C to stop.");

    // The live fixtures snapshot only covers matches currently near kickoff —
    // by the time we tail a multi-day recording, older/finished fixtures
    // have already dropped out of it. The recorder encoded whatever name it
    // resolved at *file creation time* right into the filename, so fall back
    // to that for anything the live snapshot no longer knows about.
    let mut initial = labels_from_recordings_dir(dir);
    let (snapshot_labels, initial_meta) = fetch_fixture_snapshot(&cfg.txline).await;
    initial.extend(snapshot_labels);
    let labels: api::SharedLabels = Arc::new(RwLock::new(initial));
    let meta: polymarket::SharedFixtureMeta = Arc::new(RwLock::new(initial_meta));
    spawn_label_refresh(labels.clone(), cfg.txline.clone(), Some(dir.to_string()), Some(meta.clone()));
    let engine = Arc::new(RwLock::new(engine::Engine::new(cfg.quoting.clone(), cfg.risk.clone())));
    let mut taker = taker::Taker::new(cfg.taker.clone());

    {
        let state = api::AppState::new(engine.clone(), labels.clone());
        tokio::spawn(api::broadcast_loop(state.clone()));
        let port = cfg.web.port;
        tokio::spawn(async move { spawn_api_server(state, port).await; });
    }
    spawn_settlement_verifier(engine.clone(), cfg.txline.clone(), cfg.solana.clone());
    // Notarization runs only in tail mode — the production service. Replay
    // must never publish memos for matches the chain already knows about.
    notary::spawn_notary(engine.clone(), cfg.solana.clone());
    spawn_polymarket_poller(engine.clone(), meta.clone(), cfg.polymarket.clone());

    {
        let mut eng = engine.write().unwrap();
        for (fid, match_state, in_running) in load_match_states(dir) {
            eng.seed_match_state(fid, match_state, in_running);
        }
    }

    let mut offsets = load_tail_offsets(dir);
    let mut poll_ticker = tokio::time::interval(std::time::Duration::from_millis(TAIL_POLL_MS));
    let mut dashboard_ticker = tokio::time::interval(
        std::time::Duration::from_secs(cfg.quoting.quote_refresh_secs.max(1))
    );
    let mut ticks_since_save = 0u64;
    // systemd sends SIGTERM on `systemctl restart`/`stop`, not SIGINT —
    // `ctrl_c()` alone never fires for that, so the periodic save above is
    // what actually protects a normal deploy; this handler tightens the
    // window to near-zero for a clean `systemctl` shutdown specifically.
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    loop {
        tokio::select! {
            _ = poll_ticker.tick() => {
                // Snapshot the label map instead of holding its read lock
                // across the scan: the scan takes the engine write lock per
                // line, the SSE broadcaster takes engine→labels, and a
                // queued labels *writer* (5-min refresh) blocks new readers
                // — holding labels here closed a deadlock cycle that froze
                // the whole bot mid-rebuild (seen live 2026-07-03).
                let labels_snapshot = labels.read().unwrap().clone();
                if let Err(e) = tail_new_lines(dir, &mut offsets, &engine, &mut taker, &labels_snapshot) {
                    tracing::warn!("tail scan error: {e}");
                }
                ticks_since_save += 1;
                if ticks_since_save >= SAVE_OFFSETS_EVERY_N_TICKS {
                    save_tail_offsets(dir, &offsets);
                    save_match_states(dir, &engine.read().unwrap().snapshot_match_states());
                    ticks_since_save = 0;
                }
            }
            _ = dashboard_ticker.tick() => {
                let eng = engine.read().unwrap();
                print_dashboard(&eng, &labels.read().unwrap());
            }
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("Shutting down.");
                save_tail_offsets(dir, &offsets);
                save_match_states(dir, &engine.read().unwrap().snapshot_match_states());
                break;
            }
            _ = sigterm.recv() => {
                tracing::info!("Received SIGTERM, shutting down.");
                save_tail_offsets(dir, &offsets);
                save_match_states(dir, &engine.read().unwrap().snapshot_match_states());
                break;
            }
        }
    }
    Ok(())
}

/// One file being tailed: a buffered reader parked at the first unconsumed
/// byte, plus the next complete line already parsed and waiting to be
/// merged. Only complete lines (ending in `\n`) are consumed — a concurrent
/// writer may have a partial line in flight.
struct TailCursor {
    path: std::path::PathBuf,
    reader: std::io::BufReader<std::fs::File>,
    offset: u64,
    /// True for `analytics/pm-samples-*.ndjson` files, whose lines are flat
    /// `AnalyticsSample` records rather than `{stream, ts, data}` envelopes.
    analytics: bool,
    /// (recorder ts, stream, data) of the next line, if one is ready.
    pending: Option<(u64, String, serde_json::Value)>,
}

impl TailCursor {
    fn open(path: std::path::PathBuf, offset: u64, analytics: bool) -> std::io::Result<Self> {
        use std::io::{Seek, SeekFrom};
        let mut file = std::fs::File::open(&path)?;
        file.seek(SeekFrom::Start(offset))?;
        let mut cur = Self {
            path,
            reader: std::io::BufReader::new(file),
            offset,
            analytics,
            pending: None,
        };
        cur.advance();
        Ok(cur)
    }

    /// Reads lines until one parses (or input runs out), consuming the
    /// offset for every complete line read — unparseable lines are skipped
    /// but never re-read.
    fn advance(&mut self) {
        use std::io::BufRead;
        self.pending = None;
        let mut line = String::new();
        loop {
            line.clear();
            let n = match self.reader.read_line(&mut line) {
                Ok(n) => n,
                Err(_) => return,
            };
            if n == 0 || !line.ends_with('\n') {
                return; // EOF or torn write — wait for the next poll
            }
            self.offset += n as u64;
            if line.trim().is_empty() { continue; }
            let Ok(obj) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
            self.pending = if self.analytics {
                let ts = obj["ts_ms"].as_u64().unwrap_or(0);
                Some((ts, "polymarket".to_string(), obj))
            } else {
                let ts = obj["ts"].as_u64().unwrap_or(0);
                let stream = obj["stream"].as_str().unwrap_or("").to_string();
                Some((ts, stream, obj["data"].clone()))
            };
            return;
        }
    }
}

/// Scans `dir` for `*.ndjson` files and processes bytes appended since the
/// last poll — **merged across files by the recorder's timestamp**, not
/// file-by-file. The recorder wrote all fixtures concurrently, so a rebuild
/// that consumed one whole file at a time replayed a history that never
/// happened: capital (and thus the risk gate's decisions) evolved in a
/// different order on every run. A k-way merge by (ts, path) reproduces the
/// real interleaving — every rebuild now yields the identical, chronology-
/// true history. Live tailing is unchanged in effect: new bytes arrive in
/// ts order anyway.
fn tail_new_lines(
    dir: &str,
    offsets: &mut HashMap<std::path::PathBuf, u64>,
    engine: &Arc<RwLock<engine::Engine>>,
    taker: &mut taker::Taker,
    labels: &HashMap<i64, String>,
) -> std::io::Result<()> {
    // Deterministic file order for tie-breaking equal timestamps. The
    // analytics subdirectory (recorded Polymarket samples) joins the same
    // merge: its samples are events like any other, which is exactly what
    // makes venue-shock behavior identical across live tail and rebuild.
    let is_ndjson = |p: &std::path::PathBuf| p.extension().and_then(|e| e.to_str()) == Some("ndjson");
    let mut paths: Vec<(std::path::PathBuf, bool)> = std::fs::read_dir(dir)?
        .flatten()
        .map(|e| e.path())
        .filter(is_ndjson)
        .map(|p| (p, false))
        .collect();
    if let Ok(entries) = std::fs::read_dir(std::path::Path::new(dir).join("analytics")) {
        paths.extend(entries.flatten().map(|e| e.path()).filter(is_ndjson).map(|p| (p, true)));
    }
    paths.sort();

    let mut cursors: Vec<TailCursor> = Vec::new();
    for (path, analytics) in paths {
        let len = std::fs::metadata(&path)?.len();
        let offset = offsets.get(&path).copied().unwrap_or(0);
        if len <= offset { continue; }
        cursors.push(TailCursor::open(path, offset, analytics)?);
    }

    // K-way merge: always consume the globally oldest pending line.
    loop {
        let Some(idx) = cursors.iter().enumerate()
            .filter(|(_, c)| c.pending.is_some())
            .min_by_key(|(i, c)| (c.pending.as_ref().unwrap().0, *i))
            .map(|(i, _)| i)
        else { break };

        let (_, stream, data) = cursors[idx].pending.take().expect("pending checked");
        {
            let mut eng = engine.write().unwrap();
            process_ndjson_event(&stream, data, &mut eng, taker, labels);
        }
        cursors[idx].advance();
    }

    for cur in cursors {
        offsets.insert(cur.path, cur.offset);
    }
    Ok(())
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_labels_from_recordings_dir_parses_filenames() {
        let dir = "/tmp/test_labels_from_recordings_dir";
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(format!("{dir}/18172280_Netherlands_vs_Morocco.ndjson"), "").unwrap();
        std::fs::write(format!("{dir}/18185036_fixture_18185036.ndjson"), "").unwrap();
        std::fs::write(format!("{dir}/live_2026-06-29.ndjson"), "").unwrap();
        std::fs::write(format!("{dir}/not_ndjson.txt"), "").unwrap();

        let labels = labels_from_recordings_dir(dir);

        assert_eq!(labels.get(&18172280), Some(&"Netherlands_vs_Morocco".to_string()));
        assert_eq!(labels.get(&18185036), None,
            "placeholder fixture_<id> filenames carry no name — must be skipped");
        assert_eq!(labels.len(), 1, "non-numeric-id filenames must be skipped, not panic");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_placeholder_filename_never_shadows_real_name() {
        // The recorder writes <id>_fixture_<id>.ndjson when the snapshot
        // didn't know the fixture yet, then a properly named file once it
        // does. Both exist for the same id; the real name must always win
        // regardless of read_dir order.
        let dir = "/tmp/test_placeholder_never_shadows";
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(format!("{dir}/18192996_fixture_18192996.ndjson"), "").unwrap();
        std::fs::write(format!("{dir}/18192996_Mexico_vs_England.ndjson"), "").unwrap();

        let labels = labels_from_recordings_dir(dir);
        assert_eq!(labels.get(&18192996), Some(&"Mexico_vs_England".to_string()));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_labels_from_recordings_dir_missing_dir_returns_empty() {
        let labels = labels_from_recordings_dir("/tmp/does_not_exist_xyz_123");
        assert!(labels.is_empty());
    }

    #[test]
    fn test_tail_offsets_round_trip() {
        let dir = "/tmp/test_tail_offsets_round_trip";
        std::fs::create_dir_all(dir).unwrap();

        let mut offsets = HashMap::new();
        offsets.insert(std::path::PathBuf::from(format!("{dir}/a.ndjson")), 12345u64);
        offsets.insert(std::path::PathBuf::from(format!("{dir}/b.ndjson")), 0u64);

        save_tail_offsets(dir, &offsets);
        let loaded = load_tail_offsets(dir);

        assert_eq!(loaded, offsets, "offsets must survive a save/load round trip");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_match_states_round_trip() {
        let dir = "/tmp/test_match_states_round_trip";
        std::fs::create_dir_all(dir).unwrap();

        let halftime = model::MatchState {
            home_goals: 0, away_goals: 1, clock_seconds: 2700, phase: model::MatchPhase::Regular,
            regulation_goals: None,
        };
        let states = vec![(18179764i64, halftime.clone(), true)];

        save_match_states(dir, &states);
        let loaded = load_match_states(dir);

        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].0, 18179764);
        assert_eq!(loaded[0].1.away_goals, 1);
        assert_eq!(loaded[0].1.clock_seconds, 2700);
        assert!(loaded[0].2);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_load_tail_offsets_missing_file_returns_empty() {
        let offsets = load_tail_offsets("/tmp/does_not_exist_xyz_456");
        assert!(offsets.is_empty());
    }

    #[test]
    fn test_tail_merges_files_by_timestamp() {
        // Two fixtures recorded concurrently: file order must NOT dictate
        // processing order — the recorder timestamp must. The engine's
        // global tape preserves insertion order, so it exposes the merge.
        let dir = "/tmp/test_tail_ts_merge";
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        let goal = |fid: i64, ts: u64, h: u8, a: u8| format!(
            "{{\"stream\":\"scores\",\"ts\":{ts},\"data\":{{\"FixtureId\":{fid},\"Ts\":{ts},\"Action\":\"goal\",\"Seq\":1,\"StatusId\":2,\"Stats\":{{\"1\":{h},\"2\":{a}}}}}}}\n"
        );
        // File "1_a" holds fixture 1 events at ts 100 and 300;
        // file "2_b" holds fixture 2's event at ts 200 — in between.
        std::fs::write(format!("{dir}/1_a.ndjson"),
            format!("{}{}", goal(1, 100, 1, 0), goal(1, 300, 2, 0))).unwrap();
        std::fs::write(format!("{dir}/2_b.ndjson"), goal(2, 200, 1, 0)).unwrap();

        let engine = Arc::new(RwLock::new(engine::Engine::new(
            crate::config::QuotingConfig {
                base_spread: 0.02, post_goal_mult: 3.0, endgame_mult: 1.5,
                quote_refresh_secs: 5, offer_expiry_secs: 30,
                divergence_threshold: 0.05, divergence_mult: 2.0,
                venue_shock_theta: 0.08, venue_shock_fair_quiet: 0.03,
                venue_shock_mult: 3.0,
            },
            crate::config::RiskConfig {
                capital_usdc: 1000.0, max_exposure_pct: 0.10,
                yellow_threshold_pct: 0.7, red_threshold_pct: 0.9,
                circuit_breaker_pct: 0.2,
            },
        )));
        let mut taker = taker::Taker::new(crate::config::TakerConfig {
            trade_probability: 0.0, min_stake_usdc: 1.0, max_stake_usdc: 2.0, seed: 1,
        });
        let mut offsets = HashMap::new();
        tail_new_lines(dir, &mut offsets, &engine, &mut taker, &HashMap::new()).unwrap();

        let eng = engine.read().unwrap();
        let order: Vec<(i64, u64)> = eng.recent_alerts(10).iter().rev()
            .map(|e| (e.fixture_id, e.timestamp_ms)).collect();
        assert_eq!(order, vec![(1, 100), (2, 200), (1, 300)],
            "events must interleave by recorder timestamp, not by file");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_tail_merges_analytics_pm_samples() {
        // Polymarket samples live in the analytics/ subdirectory in a flat
        // schema — the tail scan must pick them up and route them through
        // the engine as "polymarket" events (here: visible as venue prices).
        let dir = "/tmp/test_tail_analytics_merge";
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(format!("{dir}/analytics")).unwrap();
        let goal = |fid: i64, ts: u64, h: u8, a: u8| format!(
            "{{\"stream\":\"scores\",\"ts\":{ts},\"data\":{{\"FixtureId\":{fid},\"Ts\":{ts},\"Action\":\"goal\",\"Seq\":1,\"StatusId\":2,\"Stats\":{{\"1\":{h},\"2\":{a}}}}}}}\n"
        );
        std::fs::write(format!("{dir}/7_x.ndjson"), goal(7, 100, 1, 0)).unwrap();
        std::fs::write(
            format!("{dir}/analytics/pm-samples-2026-07-05.ndjson"),
            "{\"ts_ms\":150,\"fixture_id\":7,\"minute\":10,\"score\":[1,0],\"in_running\":true,\"fair\":[0.5,0.3,0.2],\"half_spread\":null,\"pm\":[0.52,0.29,0.19],\"pm_top\":[null,null,null]}\n",
        ).unwrap();

        let engine = Arc::new(RwLock::new(engine::Engine::new(
            crate::config::QuotingConfig {
                base_spread: 0.02, post_goal_mult: 3.0, endgame_mult: 1.5,
                quote_refresh_secs: 5, offer_expiry_secs: 30,
                divergence_threshold: 0.05, divergence_mult: 2.0,
                venue_shock_theta: 0.08, venue_shock_fair_quiet: 0.03,
                venue_shock_mult: 3.0,
            },
            crate::config::RiskConfig {
                capital_usdc: 1000.0, max_exposure_pct: 0.10,
                yellow_threshold_pct: 0.7, red_threshold_pct: 0.9,
                circuit_breaker_pct: 0.2,
            },
        )));
        let mut taker = taker::Taker::new(crate::config::TakerConfig {
            trade_probability: 0.0, min_stake_usdc: 1.0, max_stake_usdc: 2.0, seed: 1,
        });
        let mut offsets = HashMap::new();
        tail_new_lines(dir, &mut offsets, &engine, &mut taker, &HashMap::new()).unwrap();

        let eng = engine.read().unwrap();
        let pm = eng.polymarket(7).expect("PM sample must reach the engine via the tail merge");
        assert!((pm.home - 0.52).abs() < 1e-9);
        assert_eq!(pm.sampled_at_ms, 150);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
