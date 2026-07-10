//! Trustless settlement verification against the Merkle roots TxODDS
//! anchors on Solana.
//!
//! After a fixture settles, the bot proves the final score it settled at is
//! the same score TxODDS committed on-chain: it fetches a Merkle proof from
//! `/api/scores/stat-validation` and runs the deployed `Txoracle` program's
//! `validate_stat` instruction as a **read-only simulation**
//! (`simulateTransaction` with `sigVerify: false`). Nothing is signed,
//! nothing is submitted, no fees are paid — the fee payer is TxODDS' own
//! oracle publisher account, which we never control. A passing check means
//! the proof chain hashes up to the root stored in the
//! `daily_scores_roots` PDA for that day, i.e. the settlement is auditable
//! by anyone with an RPC endpoint.
//!
//! Everything here is hand-rolled (Borsh encoding, PDA derivation, legacy
//! transaction wire format) to avoid pulling the full Solana SDK into the
//! bot for what is one instruction and one RPC call.

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config::SolanaConfig;
use crate::error::BotError;

/// `validate_stat` instruction discriminator from the Txoracle IDL v1.5.2.
const VALIDATE_STAT_DISCRIMINATOR: [u8; 8] = [107, 197, 232, 90, 191, 136, 105, 185];
/// `SetComputeUnitLimit` (ComputeBudget instruction index 2).
const COMPUTE_UNIT_LIMIT: u32 = 1_400_000;
const COMPUTE_BUDGET_PROGRAM: &str = "ComputeBudget111111111111111111111111111111";

// ── /api/scores/stat-validation response ─────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatValidation {
    pub ts: i64,
    pub stat_to_prove: StatToProve,
    pub event_stat_root: Vec<u8>,
    pub stat_proof: Vec<ProofNode>,
    pub sub_tree_proof: Vec<ProofNode>,
    pub main_tree_proof: Vec<ProofNode>,
    pub summary: Summary,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct StatToProve {
    pub key: u32,
    pub value: i32,
    pub period: i32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProofNode {
    pub hash: Vec<u8>,
    pub is_right_sibling: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub fixture_id: i64,
    pub update_stats: UpdateStats,
    pub event_stats_sub_tree_root: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStats {
    pub update_count: i32,
    pub min_timestamp: i64,
    pub max_timestamp: i64,
}

// ── Borsh encoding (manual — all types are fixed-layout) ─────────────────────

fn put_bytes32(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), BotError> {
    if bytes.len() != 32 {
        return Err(BotError::Trading(format!("expected 32-byte hash, got {}", bytes.len())));
    }
    out.extend_from_slice(bytes);
    Ok(())
}

fn put_proof_vec(out: &mut Vec<u8>, nodes: &[ProofNode]) -> Result<(), BotError> {
    out.extend_from_slice(&(nodes.len() as u32).to_le_bytes());
    for n in nodes {
        put_bytes32(out, &n.hash)?;
        out.push(n.is_right_sibling as u8);
    }
    Ok(())
}

/// Borsh-encodes the full `validate_stat` call data for a single-stat
/// EqualTo predicate: "the anchored value of `stat` equals `expected`".
pub fn encode_validate_stat(v: &StatValidation, expected: i32) -> Result<Vec<u8>, BotError> {
    let mut d = Vec::with_capacity(1024);
    d.extend_from_slice(&VALIDATE_STAT_DISCRIMINATOR);
    // ts: i64 — the batch's min timestamp, which locates the 5-minute
    // interval root inside the daily PDA (matches the reference client).
    d.extend_from_slice(&v.summary.update_stats.min_timestamp.to_le_bytes());
    // fixture_summary: ScoresBatchSummary
    d.extend_from_slice(&v.summary.fixture_id.to_le_bytes());
    d.extend_from_slice(&v.summary.update_stats.update_count.to_le_bytes());
    d.extend_from_slice(&v.summary.update_stats.min_timestamp.to_le_bytes());
    d.extend_from_slice(&v.summary.update_stats.max_timestamp.to_le_bytes());
    put_bytes32(&mut d, &v.summary.event_stats_sub_tree_root)?;
    // fixture_proof, main_tree_proof: Vec<ProofNode>
    put_proof_vec(&mut d, &v.sub_tree_proof)?;
    put_proof_vec(&mut d, &v.main_tree_proof)?;
    // predicate: TraderPredicate { threshold: i32, comparison: EqualTo (=2) }
    d.extend_from_slice(&expected.to_le_bytes());
    d.push(2);
    // stat_a: StatTerm { ScoreStat { key u32, value i32, period i32 }, root, proof }
    d.extend_from_slice(&v.stat_to_prove.key.to_le_bytes());
    d.extend_from_slice(&v.stat_to_prove.value.to_le_bytes());
    d.extend_from_slice(&v.stat_to_prove.period.to_le_bytes());
    put_bytes32(&mut d, &v.event_stat_root)?;
    put_proof_vec(&mut d, &v.stat_proof)?;
    // stat_b: Option<StatTerm> = None, op: Option<BinaryExpression> = None
    d.push(0);
    d.push(0);
    Ok(d)
}

// ── PDA derivation ────────────────────────────────────────────────────────────

fn is_on_curve(bytes: &[u8; 32]) -> bool {
    curve25519_dalek::edwards::CompressedEdwardsY(*bytes)
        .decompress()
        .is_some()
}

/// `Pubkey::find_program_address` for `["daily_scores_roots", epochDay u16 LE]`.
pub fn daily_scores_pda(epoch_day: u16, program_id: &[u8; 32]) -> Result<[u8; 32], BotError> {
    for bump in (0u8..=255).rev() {
        let mut h = Sha256::new();
        h.update(b"daily_scores_roots");
        h.update(epoch_day.to_le_bytes());
        h.update([bump]);
        h.update(program_id);
        h.update(b"ProgramDerivedAddress");
        let candidate: [u8; 32] = h.finalize().into();
        if !is_on_curve(&candidate) {
            return Ok(candidate);
        }
    }
    Err(BotError::Trading("no valid PDA bump found".into()))
}

pub(crate) fn decode_pubkey(s: &str) -> Result<[u8; 32], BotError> {
    let v = bs58::decode(s).into_vec()
        .map_err(|e| BotError::Trading(format!("bad base58 pubkey {s}: {e}")))?;
    v.try_into().map_err(|_| BotError::Trading(format!("pubkey {s} is not 32 bytes")))
}

// ── Transaction wire format (legacy message, unsigned) ──────────────────────

pub(crate) fn put_compact_u16(out: &mut Vec<u8>, mut n: u16) {
    loop {
        let mut byte = (n & 0x7f) as u8;
        n >>= 7;
        if n != 0 { byte |= 0x80; }
        out.push(byte);
        if n == 0 { break; }
    }
}

/// Builds a base64 legacy transaction carrying [SetComputeUnitLimit,
/// validate_stat] with one blank signature — valid only for simulation
/// with `sigVerify: false`.
fn build_unsigned_tx(
    fee_payer: &[u8; 32],
    pda: &[u8; 32],
    program_id: &[u8; 32],
    ix_data: &[u8],
) -> Vec<u8> {
    let compute_budget = decode_pubkey(COMPUTE_BUDGET_PROGRAM).expect("static pubkey");

    let mut msg = Vec::with_capacity(ix_data.len() + 256);
    // header: 1 required signature, 0 readonly signed, 3 readonly unsigned
    msg.extend_from_slice(&[1, 0, 3]);
    // account keys: [fee_payer(w,s), pda(ro), compute_budget(ro), program(ro)]
    put_compact_u16(&mut msg, 4);
    msg.extend_from_slice(fee_payer);
    msg.extend_from_slice(pda);
    msg.extend_from_slice(&compute_budget);
    msg.extend_from_slice(program_id);
    // recent blockhash — all zeros; RPC replaces it (replaceRecentBlockhash)
    msg.extend_from_slice(&[0u8; 32]);
    // instructions
    put_compact_u16(&mut msg, 2);
    // 1) ComputeBudget::SetComputeUnitLimit(1_400_000)
    msg.push(2); // program index
    put_compact_u16(&mut msg, 0); // no accounts
    let mut cb = vec![2u8];
    cb.extend_from_slice(&COMPUTE_UNIT_LIMIT.to_le_bytes());
    put_compact_u16(&mut msg, cb.len() as u16);
    msg.extend_from_slice(&cb);
    // 2) Txoracle::validate_stat
    msg.push(3); // program index
    put_compact_u16(&mut msg, 1);
    msg.push(1); // account index: pda
    put_compact_u16(&mut msg, ix_data.len() as u16);
    msg.extend_from_slice(ix_data);

    // transaction = signatures (1 blank) ++ message
    let mut tx = Vec::with_capacity(msg.len() + 66);
    put_compact_u16(&mut tx, 1);
    tx.extend_from_slice(&[0u8; 64]);
    tx.extend_from_slice(&msg);
    tx
}

// ── RPC simulation ────────────────────────────────────────────────────────────

/// One verified stat check: (predicate result, slot it was evaluated at).
pub struct OnChainCheck {
    pub valid: bool,
    pub slot: u64,
}

pub async fn simulate_validate_stat(
    http: &reqwest::Client,
    cfg: &SolanaConfig,
    v: &StatValidation,
    expected: i32,
) -> Result<OnChainCheck, BotError> {
    use base64::Engine as _;

    let program_id = decode_pubkey(&cfg.program_id)?;
    let fee_payer = decode_pubkey(&cfg.fee_payer)?;
    let epoch_day = (v.summary.update_stats.min_timestamp / 86_400_000) as u16;
    let pda = daily_scores_pda(epoch_day, &program_id)?;

    let ix_data = encode_validate_stat(v, expected)?;
    let tx = build_unsigned_tx(&fee_payer, &pda, &program_id, &ix_data);
    let tx_b64 = base64::engine::general_purpose::STANDARD.encode(&tx);

    let body = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "simulateTransaction",
        "params": [tx_b64, {
            "sigVerify": false,
            "replaceRecentBlockhash": true,
            "encoding": "base64",
            "commitment": "confirmed",
        }],
    });

    // Public devnet RPCs individually flake (expired edge certs, rate
    // limits) — fall through the configured list, keep the last error.
    let mut last_err = BotError::Trading("no solana rpc_urls configured".into());
    for rpc_url in &cfg.rpc_urls {
        match simulate_on(http, rpc_url, &body).await {
            Ok(check) => return Ok(check),
            Err(e) => {
                tracing::debug!("solana rpc {rpc_url} failed: {e}");
                last_err = e;
            }
        }
    }
    Err(last_err)
}

async fn simulate_on(
    http: &reqwest::Client,
    rpc_url: &str,
    body: &serde_json::Value,
) -> Result<OnChainCheck, BotError> {
    use base64::Engine as _;

    let resp: serde_json::Value = http.post(rpc_url)
        .json(body)
        .send().await.map_err(|e| BotError::Trading(format!("solana rpc: {e}")))?
        .json().await.map_err(|e| BotError::Trading(format!("solana rpc json: {e}")))?;

    if let Some(err) = resp.get("error") {
        return Err(BotError::Trading(format!("solana rpc error: {err}")));
    }
    let value = &resp["result"]["value"];
    if !value["err"].is_null() {
        return Err(BotError::Trading(format!(
            "simulation failed: {} logs: {}", value["err"], value["logs"]
        )));
    }
    let slot = resp["result"]["context"]["slot"].as_u64().unwrap_or(0);
    let ret_b64 = value["returnData"]["data"][0].as_str()
        .ok_or_else(|| BotError::Trading("no return data from validate_stat".into()))?;
    let ret = base64::engine::general_purpose::STANDARD.decode(ret_b64)
        .map_err(|e| BotError::Trading(format!("bad return data: {e}")))?;
    Ok(OnChainCheck { valid: ret.first() == Some(&1), slot })
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn testdata() -> StatValidation {
        let raw = include_str!("../testdata/stat_validation_18172280.json");
        serde_json::from_str(raw).unwrap()
    }

    #[test]
    fn test_encode_validate_stat_matches_anchor_golden() {
        // Golden vector: the exact instruction data @coral-xyz/anchor 0.30.1
        // produced for this same API response with predicate EqualTo(1)
        // (scripts/verify-probe.ts), which devnet verified as true.
        use base64::Engine as _;
        let golden = "a8XoWr+IabnKmK0WnwEAAHhJFQEAAAAAAgAAAMqYrRafAQAAVJmtFp8BAAD8b3YlfAs6q6+ACRM/xA9CpN5RPlLkumGsSrQBer1yMQEAAABaOcgjx9qXYTkA2n68cMtI4MiXjbY1peklgEiYsRU4YQACAAAAkU6/6Jj/B4JtmD8gfioPG3XP2a8yHnTviCh4VdEvCtoAaYcQVDrnVevuLuVF7vrL333mkhToc6+v2dimow/OeXwBAQAAAAIBAAAAAQAAAAAAAABaOcgjx9qXYTkA2n68cMtI4MiXjbY1peklgEiYsRU4YQYAAAA2PwErdLnIjYKMgJpWjcUGJyFIZkFa6zbvbv+8MGF0HwEJQv0Ymw5apSu4+LIHQr9RLyIJ5oxxoGxfWBjiT+NnxwGzr94dQMELheFniPrVop0bV6iJsgEfdFo6BuIv2sNjAQH+LyjiUWa4Zr1tDQXUZmIUUgSliwhniq3tpoY+/FbZLwFpKMl02psch7uY0OdG1dfUaxqUCRVstxcx8W+z//ka9QFZ5oHKRfeW6dYK/sc+D7O+o4pGB1MM1cj1t7R/gCi4qQEAAA==";
        let encoded = encode_validate_stat(&testdata(), 1).unwrap();
        assert_eq!(
            base64::engine::general_purpose::STANDARD.encode(&encoded),
            golden,
        );
    }

    #[test]
    fn test_daily_scores_pda_matches_web3js() {
        // Golden: PublicKey.findProgramAddressSync for epochDay 20634 on the
        // devnet program computed BcLwqHJehs8ut8ycRo6NhCGsrtmRnkZbFMm273SdcPGe.
        let program = decode_pubkey("6pW64gN1s2uqjHkn1unFeEjAwJkPGHoppGvS715wyP2J").unwrap();
        let pda = daily_scores_pda(20634, &program).unwrap();
        assert_eq!(bs58::encode(pda).into_string(), "BcLwqHJehs8ut8ycRo6NhCGsrtmRnkZbFMm273SdcPGe");
    }

    #[test]
    fn test_epoch_day_from_min_timestamp() {
        let v = testdata();
        assert_eq!(v.summary.update_stats.min_timestamp / 86_400_000, 20634);
    }
}
