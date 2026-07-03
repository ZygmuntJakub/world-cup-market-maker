/**
 * One-off probe: verify a settled fixture's final score against the Merkle
 * root TxODDS anchors on Solana devnet, via the Txoracle `validate_stat`
 * view (read-only simulation — no funds move).
 *
 * Usage: npx tsx verify-probe.ts <fixtureId> <seq> <statKey> <expectedValue>
 */
import * as anchor from "@coral-xyz/anchor";
import { Connection, Keypair, PublicKey, ComputeBudgetProgram, TransactionMessage, VersionedTransaction } from "@solana/web3.js";
import { BN } from "@coral-xyz/anchor";
import axios from "axios";
import * as fs from "fs";
import * as path from "path";

const [fixtureId, seq, statKey, expected] = process.argv.slice(2).map(Number);
if (!fixtureId || !seq || !statKey || Number.isNaN(expected)) {
  console.error("usage: npx tsx verify-probe.ts <fixtureId> <seq> <statKey> <expectedValue>");
  process.exit(1);
}

// Read TxLINE credentials from ../config.toml (same file the bot uses)
const cfg = fs.readFileSync(path.join(__dirname, "..", "config.toml"), "utf8");
const jwt = /^jwt\s*=\s*"(.*)"/m.exec(cfg)![1];
const apiToken = /^api_token\s*=\s*"(.*)"/m.exec(cfg)![1];
const baseURL = /^base_url\s*=\s*"(.*)"/m.exec(cfg)![1];

const http = axios.create({
  timeout: 30000,
  headers: { Authorization: `Bearer ${jwt}`, "X-Api-Token": apiToken },
  baseURL,
});

function toBytes32(value: string | number[] | Uint8Array): number[] {
  const bytes = Array.isArray(value)
    ? Uint8Array.from(value)
    : value instanceof Uint8Array
      ? value
      : (value as string).startsWith("0x")
        ? Buffer.from((value as string).slice(2), "hex")
        : Buffer.from(value as string, "base64");
  if (bytes.length !== 32) throw new Error(`expected 32 bytes, got ${bytes.length}`);
  return Array.from(bytes);
}

const toProofNodes = (nodes: Array<{ hash: any; isRightSibling: boolean }>) =>
  nodes.map((n) => ({ hash: toBytes32(n.hash), isRightSibling: n.isRightSibling }));

async function main() {
  const { data: v } = await http.get("/api/scores/stat-validation", {
    params: { fixtureId, seq, statKey },
  });

  console.log("statToProve:", v.statToProve);

  const connection = new Connection(process.env.RPC_URL ?? "https://api.devnet.solana.com", "confirmed");
  const dummy = Keypair.generate();
  // Unsigned simulation (sigVerify: false) — any funded system account can
  // be the fee payer; TxODDS' own oracle publisher always is.
  const feePayer = new PublicKey("7jKowNzrDTttsVEVGJzDpvX19H2hpWsxYcZix5feKxSg");
  const provider = new anchor.AnchorProvider(connection, new anchor.Wallet(dummy), {});
  const idl = JSON.parse(fs.readFileSync(path.join(__dirname, "txoracle-devnet-idl.json"), "utf8"));
  const program = new anchor.Program(idl as anchor.Idl, provider);

  const fixtureSummary = {
    fixtureId: new BN(v.summary.fixtureId),
    updateStats: {
      updateCount: v.summary.updateStats.updateCount,
      minTimestamp: new BN(v.summary.updateStats.minTimestamp),
      maxTimestamp: new BN(v.summary.updateStats.maxTimestamp),
    },
    eventsSubTreeRoot: toBytes32(v.summary.eventStatsSubTreeRoot),
  };
  const stat1 = {
    statToProve: v.statToProve,
    eventStatRoot: toBytes32(v.eventStatRoot),
    statProof: toProofNodes(v.statProof),
  };

  const targetTs = v.summary.updateStats.minTimestamp;
  const epochDay = Math.floor(targetTs / 86400000);
  const [dailyScoresPda] = PublicKey.findProgramAddressSync(
    [Buffer.from("daily_scores_roots"), new BN(epochDay).toArrayLike(Buffer, "le", 2)],
    program.programId
  );
  console.log("epochDay:", epochDay, "PDA:", dailyScoresPda.toBase58());

  const computeBudgetIx = ComputeBudgetProgram.setComputeUnitLimit({ units: 1_400_000 });

  // Predicate: statValue == expected  (EqualTo)
  const ix = await program.methods
    .validateStat(
      new BN(targetTs),
      fixtureSummary,
      toProofNodes(v.subTreeProof),
      toProofNodes(v.mainTreeProof),
      { threshold: expected, comparison: { equalTo: {} } },
      stat1,
      null,
      null
    )
    .accounts({ dailyScoresMerkleRoots: dailyScoresPda })
    .instruction();

  console.log("IX_DATA_B64:", Buffer.from(ix.data).toString("base64"));
  console.log("IX_KEYS:", ix.keys.map(k => `${k.pubkey.toBase58()} w=${k.isWritable} s=${k.isSigner}`));
  const msg = new TransactionMessage({
    payerKey: feePayer,
    recentBlockhash: "11111111111111111111111111111111",
    instructions: [computeBudgetIx, ix],
  }).compileToV0Message();
  const tx = new VersionedTransaction(msg);

  const sim = await connection.simulateTransaction(tx, {
    sigVerify: false,
    replaceRecentBlockhash: true,
  });
  if (sim.value.err) {
    console.error("simulation error:", sim.value.err, sim.value.logs);
    process.exit(1);
  }
  const ret = sim.value.returnData;
  const isValid = ret ? Buffer.from(ret.data[0], "base64")[0] === 1 : false;
  console.log("slot:", sim.context.slot);
  console.log(`ON-CHAIN VERIFY statKey=${statKey} == ${expected}:`, isValid);
}

main().catch((e) => { console.error("FAILED:", e); if (e.simulationResponse) console.error("logs:", e.simulationResponse.logs); if (e.logs) console.error("logs:", e.logs); process.exit(1); });
