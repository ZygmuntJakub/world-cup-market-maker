//! Autonomous on-chain notarization of the bot's own track record.
//!
//! `solana.rs` proves the *inputs* to settlement (TxLINE's counters) are
//! untampered; this module makes the *output* — the settlement history and
//! P&L — tamper-evident too. After every real (traded) settlement the bot
//! publishes a Memo transaction on Solana devnet carrying a chained SHA-256
//! over the whole history up to that match. Each memo commits to everything
//! before it, so the published track record cannot be quietly rewritten
//! after the fact: anyone can replay our recordings, recompute the chain,
//! and diff it against the memos under the notary account.
//!
//! Deduplication is stateless by design. The bot's local state is wiped on
//! every restart (deterministic rebuild), so the notary instead reads its
//! own most recent memo back from the chain (`getSignaturesForAddress`
//! returns memo bodies) and resumes from there — the blockchain itself is
//! the notary's memory. If the recomputed chain disagrees with what was
//! already published (history rewritten under us), notarization halts
//! loudly rather than fork the record.

use std::sync::{Arc, RwLock};

use ed25519_dalek::Signer as _;
use sha2::{Digest, Sha256};

use crate::config::SolanaConfig;
use crate::engine::{Engine, SettledMatch, TapeKind};
use crate::error::BotError;
use crate::solana::{decode_pubkey, put_compact_u16};

/// SPL Memo v2 — takes no accounts, instruction data is the memo bytes.
const MEMO_PROGRAM: &str = "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr";
const NOTARY_POLL_SECS: u64 = 30;

// ── Keypair ───────────────────────────────────────────────────────────────────

pub struct NotaryKey {
    signing: ed25519_dalek::SigningKey,
}

impl NotaryKey {
    /// Loads a Solana-CLI-format keypair (JSON array of 64 bytes), or
    /// generates and saves one if the file doesn't exist yet — the service
    /// must come up on a fresh VPS without a manual keygen step.
    pub fn load_or_generate(path: &str) -> Result<Self, BotError> {
        if std::path::Path::new(path).exists() {
            let text = std::fs::read_to_string(path)
                .map_err(|e| BotError::Config(format!("notary keypair {path}: {e}")))?;
            let bytes: Vec<u8> = serde_json::from_str(&text)
                .map_err(|e| BotError::Config(format!("notary keypair {path}: {e}")))?;
            let seed: [u8; 32] = bytes.get(..32)
                .and_then(|s| s.try_into().ok())
                .ok_or_else(|| BotError::Config(format!("notary keypair {path}: expected ≥32 bytes")))?;
            Ok(Self { signing: ed25519_dalek::SigningKey::from_bytes(&seed) })
        } else {
            let signing = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
            // Solana CLI format: seed ‖ pubkey, so the file round-trips
            // with `solana-keygen` / web3.js tooling.
            let mut full = signing.to_bytes().to_vec();
            full.extend_from_slice(signing.verifying_key().as_bytes());
            let json = serde_json::to_string(&full)
                .map_err(|e| BotError::Config(format!("notary keypair encode: {e}")))?;
            std::fs::write(path, json)
                .map_err(|e| BotError::Config(format!("notary keypair {path}: {e}")))?;
            Ok(Self { signing })
        }
    }

    pub fn pubkey(&self) -> [u8; 32] {
        self.signing.verifying_key().to_bytes()
    }

    pub fn pubkey_b58(&self) -> String {
        bs58::encode(self.pubkey()).into_string()
    }
}

// ── Settlement chain ──────────────────────────────────────────────────────────

/// Head of the superseded v1 chain (n=22, account Hn22mQ…), frozen forever.
///
/// v1 was notarized under a settlement-accounting bug: `LegBook` settled
/// matched flow at a direction-pooled VWAP, destroying the spread income —
/// every v1 P&L is systematically understated. The fix changes rebuilt
/// history, and the notary's whole job is to make silent rewrites
/// impossible — so the correction is itself an on-chain event: v2's genesis
/// commits to the v1 head (below), and a plain-text restatement memo
/// explains the reason. The v1 memos stay on the chain forever; anyone can
/// still verify what we published before the correction, and why it moved.
const V1_HEAD: &str = "df28b5629bc003a8eaf0df11abdbf663dd27cd37b27d238a8f920e4a18d31508";

/// Domain-separated genesis, cryptographically linked to the v1 chain it
/// supersedes — the restated record acknowledges its own history.
fn genesis() -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"wcmm-notary-v2:");
    h.update(V1_HEAD.as_bytes());
    h.finalize().into()
}

fn restatement_memo() -> String {
    format!(
        "wcmm v2 restatement supersedes_v1={V1_HEAD} reason=settlement accounting fix: \
         direction-pooled VWAP settled matched flow to zero, destroying spread income; \
         history restated deterministically from recordings under per-fill P&L"
    )
}

/// One link: hash the previous link with the canonical encoding of one
/// settled match. P&L is hashed as integer micro-USDC — float formatting
/// must never be able to change the chain.
fn chain_step(prev: &[u8; 32], m: &SettledMatch) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(prev);
    h.update(m.fixture_id.to_le_bytes());
    h.update(m.timestamp_ms.to_le_bytes());
    h.update([m.home_goals, m.away_goals]);
    h.update(format!("{:?}", m.result).as_bytes());
    h.update(m.trades.to_le_bytes());
    h.update(((m.realized_pnl * 1e6).round() as i64).to_le_bytes());
    h.finalize().into()
}

/// The notarized view of history: only genuinely traded settlements, in
/// deterministic order. Must stay in lockstep with the dashboard's history
/// filter — the chain notarizes exactly the track record we display.
fn notarized_history(engine: &Engine) -> Vec<SettledMatch> {
    let mut v: Vec<SettledMatch> = engine.settlement_history().iter()
        .filter(|s| s.trades > 0)
        .cloned()
        .collect();
    v.sort_by_key(|s| (s.timestamp_ms, s.fixture_id));
    v
}

fn memo_text(n: usize, m: &SettledMatch, chain: &[u8; 32]) -> String {
    format!(
        "wcmm v2 n={n} fixture={} ft={}-{} result={:?} trades={} pnl={:+.2} capital={:.2} chain={}",
        m.fixture_id, m.home_goals, m.away_goals, m.result,
        m.trades, m.realized_pnl, m.capital_after,
        hex(chain),
    )
}

fn hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ── Memo transaction ──────────────────────────────────────────────────────────

/// Builds and signs a legacy transaction: fee payer = notary, one Memo
/// instruction, no other accounts.
fn build_memo_tx(key: &NotaryKey, blockhash: &[u8; 32], memo: &str) -> Vec<u8> {
    let memo_program = decode_pubkey(MEMO_PROGRAM).expect("static pubkey");

    let mut msg = Vec::with_capacity(memo.len() + 160);
    // header: 1 required signature, 0 readonly signed, 1 readonly unsigned
    msg.extend_from_slice(&[1, 0, 1]);
    put_compact_u16(&mut msg, 2);
    msg.extend_from_slice(&key.pubkey());
    msg.extend_from_slice(&memo_program);
    msg.extend_from_slice(blockhash);
    put_compact_u16(&mut msg, 1);
    msg.push(1); // program index: memo
    put_compact_u16(&mut msg, 0); // no accounts
    put_compact_u16(&mut msg, memo.len() as u16);
    msg.extend_from_slice(memo.as_bytes());

    let sig = key.signing.sign(&msg);
    let mut tx = Vec::with_capacity(msg.len() + 66);
    put_compact_u16(&mut tx, 1);
    tx.extend_from_slice(&sig.to_bytes());
    tx.extend_from_slice(&msg);
    tx
}

// ── RPC ───────────────────────────────────────────────────────────────────────

async fn rpc_call(
    http: &reqwest::Client,
    rpc_url: &str,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, BotError> {
    let body = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let resp: serde_json::Value = http.post(rpc_url)
        .json(&body)
        .send().await.map_err(|e| BotError::Trading(format!("{method}: {e}")))?
        .json().await.map_err(|e| BotError::Trading(format!("{method} json: {e}")))?;
    if let Some(err) = resp.get("error") {
        return Err(BotError::Trading(format!("{method} rpc error: {err}")));
    }
    Ok(resp["result"].clone())
}

/// Runs `f`'s RPC against each configured endpoint until one succeeds —
/// same fallback discipline as the settlement verifier.
async fn with_rpc_fallback<T, F, Fut>(cfg: &SolanaConfig, mut f: F) -> Result<T, BotError>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<T, BotError>>,
{
    let mut last_err = BotError::Trading("no solana rpc_urls configured".into());
    for rpc_url in &cfg.rpc_urls {
        match f(rpc_url.clone()).await {
            Ok(v) => return Ok(v),
            Err(e) => {
                tracing::debug!("notary rpc {rpc_url} failed: {e}");
                last_err = e;
            }
        }
    }
    Err(last_err)
}

async fn latest_blockhash(http: &reqwest::Client, rpc_url: &str) -> Result<[u8; 32], BotError> {
    let result = rpc_call(http, rpc_url, "getLatestBlockhash",
        serde_json::json!([{ "commitment": "confirmed" }])).await?;
    let b58 = result["value"]["blockhash"].as_str()
        .ok_or_else(|| BotError::Trading("no blockhash in response".into()))?;
    decode_pubkey(b58)
}

async fn send_memo(
    http: &reqwest::Client,
    rpc_url: &str,
    key: &NotaryKey,
    memo: &str,
) -> Result<String, BotError> {
    use base64::Engine as _;
    let blockhash = latest_blockhash(http, rpc_url).await?;
    let tx = build_memo_tx(key, &blockhash, memo);
    let tx_b64 = base64::engine::general_purpose::STANDARD.encode(&tx);
    // preflightCommitment must match the blockhash's commitment — the
    // default (finalized) rejects a confirmed-but-not-finalized blockhash
    // with BlockhashNotFound.
    let result = rpc_call(http, rpc_url, "sendTransaction",
        serde_json::json!([tx_b64, { "encoding": "base64", "preflightCommitment": "confirmed" }])).await?;
    result.as_str()
        .map(str::to_string)
        .ok_or_else(|| BotError::Trading("sendTransaction returned no signature".into()))
}

async fn balance_lamports(
    http: &reqwest::Client,
    rpc_url: &str,
    pubkey_b58: &str,
) -> Result<u64, BotError> {
    let result = rpc_call(http, rpc_url, "getBalance", serde_json::json!([pubkey_b58])).await?;
    result["value"].as_u64().ok_or_else(|| BotError::Trading("no balance in response".into()))
}

/// Reads the notary's own latest memo back off the chain:
/// (count already notarized, chain hex it ended on). (0, genesis) if the
/// account has no memo history yet.
async fn last_notarized(
    http: &reqwest::Client,
    rpc_url: &str,
    pubkey_b58: &str,
) -> Result<(usize, String), BotError> {
    let result = rpc_call(http, rpc_url, "getSignaturesForAddress",
        serde_json::json!([pubkey_b58, { "limit": 50 }])).await?;
    let entries = result.as_array()
        .ok_or_else(|| BotError::Trading("getSignaturesForAddress: not an array".into()))?;
    // Newest first; skip failed txs, non-notary memos, and superseded v1
    // entries (they stay on-chain as the pre-restatement record).
    for e in entries {
        if !e["err"].is_null() { continue; }
        let Some(memo) = e["memo"].as_str() else { continue };
        // RPC prefixes memos with "[len] "
        let Some(idx) = memo.find("wcmm v2 ") else { continue };
        if let Some((n, chain)) = parse_memo(&memo[idx..]) {
            return Ok((n, chain));
        }
    }
    Ok((0, hex(&genesis())))
}

fn parse_memo(memo: &str) -> Option<(usize, String)> {
    let n = memo.split_whitespace()
        .find_map(|w| w.strip_prefix("n="))?
        .parse().ok()?;
    let chain = memo.split_whitespace()
        .find_map(|w| w.strip_prefix("chain="))?
        .to_string();
    Some((n, chain))
}

// ── Task ──────────────────────────────────────────────────────────────────────

/// Background notary: watches the settlement history and publishes one memo
/// per newly settled (traded) match. Never gates trading or settlement —
/// pure attestation, retried through RPC flakes on the next tick.
pub fn spawn_notary(engine: Arc<RwLock<Engine>>, cfg: SolanaConfig) {
    if !cfg.enabled {
        return;
    }
    let Some(path) = cfg.notary_keypair_path.clone() else {
        tracing::info!("Track-record notarization disabled (no notary_keypair_path).");
        return;
    };
    let key = match NotaryKey::load_or_generate(&path) {
        Ok(k) => k,
        Err(e) => {
            tracing::error!("Notary keypair unavailable, notarization disabled: {e}");
            return;
        }
    };
    tracing::info!("Notary identity: {} (devnet)", key.pubkey_b58());

    tokio::spawn(async move {
        let http = reqwest::Client::new();
        let pubkey = key.pubkey_b58();

        // How many settlements the chain already knows about. Synced from
        // the chain itself on the first successful tick.
        let mut done: Option<usize> = None;
        // Whether the v2 restatement preamble is already on-chain — implied
        // by any existing v2 entry, otherwise published before entry n=1.
        let mut restated = false;
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(NOTARY_POLL_SECS));

        loop {
            ticker.tick().await;

            if done.is_none() {
                let sync = with_rpc_fallback(&cfg, |rpc| {
                    let (http, pubkey) = (&http, &pubkey);
                    async move { last_notarized(http, &rpc, pubkey).await }
                }).await;
                match sync {
                    Ok((n, chain)) => {
                        tracing::info!("Notary sync: {n} settlement(s) already on-chain (chain …{})",
                            &chain[chain.len().saturating_sub(8)..]);
                        // Cross-check our recomputed chain against the
                        // published head before appending anything.
                        let history = notarized_history(&engine.read().unwrap());
                        if n > 0 {
                            if history.len() < n {
                                tracing::warn!(
                                    "Notary: chain has {n} entries but local history only {} — \
                                     waiting for rebuild to catch up", history.len());
                                continue;
                            }
                            let mut h = genesis();
                            for m in &history[..n] {
                                h = chain_step(&h, m);
                            }
                            if hex(&h) != chain {
                                tracing::error!(
                                    "Notary HALTED: recomputed chain {} disagrees with published {} \
                                     at n={n} — history was rewritten; refusing to fork the record",
                                    hex(&h), chain);
                                return;
                            }
                        }
                        let balance = with_rpc_fallback(&cfg, |rpc| {
                            let (http, pubkey) = (&http, &pubkey);
                            async move { balance_lamports(http, &rpc, pubkey).await }
                        }).await;
                        match balance {
                            Ok(0) => tracing::warn!(
                                "Notary account {pubkey} has 0 lamports — fund it: \
                                 solana airdrop 1 {pubkey} --url devnet"),
                            Ok(l) => tracing::info!("Notary balance: {} SOL", l as f64 / 1e9),
                            Err(e) => tracing::debug!("notary balance check failed: {e}"),
                        }
                        if n > 0 {
                            restated = true; // v2 entries exist — preamble already published
                        }
                        done = Some(n);
                    }
                    Err(e) => {
                        tracing::warn!("Notary sync failed (will retry): {e}");
                        continue;
                    }
                }
            }
            let Some(mut n_done) = done else { continue };

            let history = notarized_history(&engine.read().unwrap());
            if history.len() <= n_done {
                continue;
            }

            // The restatement preamble precedes entry n=1: a plain-text memo
            // naming the superseded v1 head and the reason, so the explorer
            // reads as "correction declared, then the restated record".
            if n_done == 0 && !restated {
                match with_rpc_fallback(&cfg, |rpc| {
                    let key = &key;
                    let http = &http;
                    async move { send_memo(http, &rpc, key, &restatement_memo()).await }
                }).await {
                    Ok(sig) => {
                        tracing::info!("Notary v2 restatement published (tx {sig})");
                        restated = true;
                    }
                    Err(e) => {
                        tracing::warn!("Notary restatement failed (will retry next tick): {e}");
                        continue;
                    }
                }
            }

            // Recompute the chain from genesis (cheap: tens of entries),
            // publish the links past what's already on-chain.
            let mut h = genesis();
            for (i, m) in history.iter().enumerate() {
                h = chain_step(&h, m);
                if i < n_done {
                    continue;
                }
                let memo = memo_text(i + 1, m, &h);
                match with_rpc_fallback(&cfg, |rpc| {
                    let key = &key;
                    let memo = memo.clone();
                    let http = &http;
                    async move { send_memo(http, &rpc, key, &memo).await }
                }).await {
                    Ok(sig) => {
                        tracing::info!(
                            "Fixture {} track record notarized on devnet (n={}, tx {sig})",
                            m.fixture_id, i + 1);
                        engine.write().unwrap().set_notarization(m.fixture_id, sig);
                        n_done = i + 1;
                        done = Some(n_done);
                        // Pace the burst a rebuild produces — public devnet
                        // RPCs rate-limit rapid-fire sends.
                        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Notarizing fixture {} failed (will retry next tick): {e}",
                            m.fixture_id);
                        break;
                    }
                }
            }
        }
    });
}

/// Lets the engine tag the tape/table entry once a memo lands.
pub fn tape_detail(sig: &str) -> (TapeKind, String) {
    (TapeKind::Notarised, format!("track record notarized on devnet · {}…", &sig[..sig.len().min(12)]))
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::position::Leg;

    fn settled(fid: i64, ts: u64, pnl: f64) -> SettledMatch {
        SettledMatch {
            fixture_id: fid, timestamp_ms: ts,
            home_goals: 2, away_goals: 1, result: Leg::Home,
            trades: 10, realized_pnl: pnl, capital_after: 1000.0 + pnl,
        }
    }

    #[test]
    fn test_chain_is_deterministic_and_order_sensitive() {
        let a = settled(1, 100, 5.0);
        let b = settled(2, 200, -3.0);
        let h_ab = chain_step(&chain_step(&genesis(), &a), &b);
        let h_ab2 = chain_step(&chain_step(&genesis(), &a), &b);
        let h_ba = chain_step(&chain_step(&genesis(), &b), &a);
        assert_eq!(h_ab, h_ab2, "same history must produce the same chain");
        assert_ne!(h_ab, h_ba, "reordered history must produce a different chain");
    }

    #[test]
    fn test_chain_detects_pnl_tampering() {
        let honest = settled(1, 100, -22.59);
        let mut doctored = honest.clone();
        doctored.realized_pnl = 22.59;
        assert_ne!(chain_step(&genesis(), &honest), chain_step(&genesis(), &doctored));
    }

    #[test]
    fn test_v2_genesis_commits_to_v1_head() {
        // The restated chain must be domain-separated from v1 AND derived
        // from the superseded head — moving V1_HEAD moves every v2 hash.
        let v1_genesis: [u8; 32] = Sha256::digest(b"wcmm-notary-v1").into();
        assert_ne!(genesis(), v1_genesis);
        let expected: [u8; 32] = {
            let mut h = Sha256::new();
            h.update(b"wcmm-notary-v2:");
            h.update(V1_HEAD.as_bytes());
            h.finalize().into()
        };
        assert_eq!(genesis(), expected);
    }

    #[test]
    fn test_restatement_memo_names_superseded_head_and_parses_as_no_entry() {
        let memo = restatement_memo();
        assert!(memo.contains(V1_HEAD));
        assert!(memo.starts_with("wcmm v2 restatement"));
        assert!(parse_memo(&memo).is_none(),
            "restatement memo must not parse as a chain entry (no n=/chain=)");
    }

    #[test]
    fn test_memo_round_trips_through_parser() {
        let m = settled(18202701, 1783455310988, -22.59);
        let h = chain_step(&genesis(), &m);
        let memo = memo_text(1, &m, &h);
        let (n, chain) = parse_memo(&memo).expect("own memo must parse");
        assert_eq!(n, 1);
        assert_eq!(chain, hex(&h));
    }

    #[test]
    fn test_memo_tx_signature_verifies_over_message() {
        use ed25519_dalek::Verifier as _;
        let dir = std::env::temp_dir().join("wcmm_notary_test_key.json");
        let _ = std::fs::remove_file(&dir);
        let key = NotaryKey::load_or_generate(dir.to_str().unwrap()).unwrap();

        let blockhash = [7u8; 32];
        let tx = build_memo_tx(&key, &blockhash, "wcmm v2 n=1 test");
        // wire: compact-u16 sig count (1 byte for count=1) ‖ 64-byte sig ‖ message
        assert_eq!(tx[0], 1);
        let sig = ed25519_dalek::Signature::from_bytes(tx[1..65].try_into().unwrap());
        let msg = &tx[65..];
        key.signing.verifying_key().verify(msg, &sig)
            .expect("embedded signature must verify over the message bytes");

        std::fs::remove_file(&dir).unwrap();
    }

    #[test]
    fn test_keypair_file_round_trips() {
        let path = std::env::temp_dir().join("wcmm_notary_roundtrip.json");
        let _ = std::fs::remove_file(&path);
        let a = NotaryKey::load_or_generate(path.to_str().unwrap()).unwrap();
        let b = NotaryKey::load_or_generate(path.to_str().unwrap()).unwrap();
        assert_eq!(a.pubkey(), b.pubkey(), "reload must yield the same identity");
        // Solana CLI format: 64-byte JSON array.
        let bytes: Vec<u8> = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(bytes.len(), 64);
        std::fs::remove_file(&path).unwrap();
    }
}
