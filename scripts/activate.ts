/**
 * TxLINE API token activation script.
 *
 * Usage:
 *   npx tsx activate.ts [devnet|mainnet] [/path/to/keypair.json]
 *
 * Steps:
 *   1. POST /auth/guest/start          → jwt
 *   2. On-chain subscribe()            → txSig
 *   3. Sign "${txSig}::${jwt}"         → walletSignature
 *   4. POST /api/token/activate        → apiToken
 *   5. Write jwt + apiToken to stdout and txline-tokens.toml
 */

import * as anchor from "@coral-xyz/anchor";
import {
  Connection,
  Keypair,
  PublicKey,
  SystemProgram,
} from "@solana/web3.js";
import {
  ASSOCIATED_TOKEN_PROGRAM_ID,
  TOKEN_2022_PROGRAM_ID,
  getAssociatedTokenAddressSync,
  getOrCreateAssociatedTokenAccount,
} from "@solana/spl-token";
import axios from "axios";
import * as nacl from "tweetnacl";
import * as fs from "fs";
import * as path from "path";
import * as os from "os";

// ── Config ────────────────────────────────────────────────────────────────────

const NETWORKS = {
  devnet: {
    rpcUrl: "https://api.devnet.solana.com",
    apiOrigin: "https://txline-dev.txodds.com",
    programId: new PublicKey("6pW64gN1s2uqjHkn1unFeEjAwJkPGHoppGvS715wyP2J"),
    txlMint: new PublicKey("4Zao8ocPhmMgq7PdsYWyxvqySMGx7xb9cMftPMkEokRG"),
  },
  mainnet: {
    rpcUrl: "https://api.mainnet-beta.solana.com",
    apiOrigin: "https://txline.txodds.com",
    programId: new PublicKey("9ExbZjAapQww1vfcisDmrngPinHTEfpjYRWMunJgcKaA"),
    txlMint: new PublicKey("Zhw9TVKp68a1QrftncMSd6ELXKDtpVMNuMGr1jNwdeL"),
  },
} as const;

// World Cup Free Tier (service levels 1 and 12 are free for the hackathon)
const SERVICE_LEVEL_ID = 1;  // 1 = 60s delay, 12 = real-time
const DURATION_WEEKS = 4;
const SELECTED_LEAGUES: number[] = []; // empty = all included leagues

// ── Main ──────────────────────────────────────────────────────────────────────

async function main() {
  const networkArg = (process.argv[2] ?? "devnet") as keyof typeof NETWORKS;
  if (!(networkArg in NETWORKS)) {
    console.error(`Unknown network: ${networkArg}. Use "devnet" or "mainnet".`);
    process.exit(1);
  }
  const cfg = NETWORKS[networkArg];

  const keypairPath =
    process.argv[3] ?? path.join(os.homedir(), ".config/solana/id.json");

  const keypair = loadKeypair(keypairPath);
  console.log(`Network : ${networkArg}`);
  console.log(`Wallet  : ${keypair.publicKey.toBase58()}`);
  console.log(`API     : ${cfg.apiOrigin}\n`);

  // ── Step 1: Guest JWT ──────────────────────────────────────────────────────
  console.log("Step 1: Getting guest JWT...");
  const jwt = await getGuestJwt(cfg.apiOrigin);
  console.log(`  jwt = ${jwt.slice(0, 32)}...\n`);

  // ── Step 2: On-chain subscribe ─────────────────────────────────────────────
  console.log("Step 2: Subscribing on-chain...");
  const txSig = await subscribeOnChain(cfg, keypair);
  console.log(`  txSig = ${txSig}\n`);

  // ── Step 3: Sign activation message ───────────────────────────────────────
  console.log("Step 3: Signing activation message...");
  const message = `${txSig}:${SELECTED_LEAGUES.join(",")}:${jwt}`;
  const walletSignature = signMessage(message, keypair);
  console.log(`  message = "${message.slice(0, 60)}..."\n`);

  // ── Step 4: Activate API token ─────────────────────────────────────────────
  console.log("Step 4: Activating API token...");
  const apiToken = await activateToken(cfg.apiOrigin, jwt, {
    txSig,
    walletSignature,
    leagues: SELECTED_LEAGUES,
  });
  console.log(`  apiToken = ${apiToken.slice(0, 32)}...\n`);

  // ── Step 5: Save results ───────────────────────────────────────────────────
  const toml = [
    `[txline]`,
    `jwt       = "${jwt}"`,
    `api_token = "${apiToken}"`,
    `base_url  = "${cfg.apiOrigin}"`,
    ``,
  ].join("\n");

  fs.writeFileSync("txline-tokens.toml", toml);

  console.log("✅ Done! Tokens saved to txline-tokens.toml\n");
  console.log("Copy these lines into your config.toml:\n");
  console.log(toml);
}

// ── Steps ─────────────────────────────────────────────────────────────────────

async function getGuestJwt(apiOrigin: string): Promise<string> {
  const resp = await axios.post(`${apiOrigin}/auth/guest/start`);
  const token = typeof resp.data === "string" ? resp.data : resp.data?.token;
  if (!token) throw new Error(`/auth/guest/start returned no token: ${JSON.stringify(resp.data)}`);
  return token;
}

async function subscribeOnChain(
  cfg: (typeof NETWORKS)[keyof typeof NETWORKS],
  keypair: Keypair
): Promise<string> {
  const connection = new Connection(cfg.rpcUrl, "confirmed");
  const wallet = new anchor.Wallet(keypair);
  const provider = new anchor.AnchorProvider(connection, wallet, {
    commitment: "confirmed",
    preflightCommitment: "confirmed",
  });

  // Derive PDAs
  const [pricingMatrix] = PublicKey.findProgramAddressSync(
    [Buffer.from("pricing_matrix")],
    cfg.programId
  );
  const [tokenTreasuryPda] = PublicKey.findProgramAddressSync(
    [Buffer.from("token_treasury_v2")],
    cfg.programId
  );
  const tokenTreasuryVault = getAssociatedTokenAddressSync(
    cfg.txlMint,
    tokenTreasuryPda,
    true,
    TOKEN_2022_PROGRAM_ID
  );
  const userTokenAccount = getAssociatedTokenAddressSync(
    cfg.txlMint,
    keypair.publicKey,
    false,
    TOKEN_2022_PROGRAM_ID
  );

  // Ensure user's TxL token account exists (required even if balance is 0)
  console.log("  Creating TxL token account if needed...");
  await getOrCreateAssociatedTokenAccount(
    connection,
    keypair,
    cfg.txlMint,
    keypair.publicKey,
    false,
    "confirmed",
    { commitment: "confirmed" },
    TOKEN_2022_PROGRAM_ID,
    ASSOCIATED_TOKEN_PROGRAM_ID
  );

  // Fetch IDL on-chain
  const idl = await anchor.Program.fetchIdl(cfg.programId, provider);
  if (!idl) {
    throw new Error(
      `Could not fetch IDL for program ${cfg.programId.toBase58()}. ` +
      `Make sure you're on the right network.`
    );
  }

  const program = new anchor.Program(idl, provider);

  const txSig = await (program.methods as any)
    .subscribe(SERVICE_LEVEL_ID, DURATION_WEEKS)
    .accounts({
      user: keypair.publicKey,
      pricingMatrix,
      tokenMint: cfg.txlMint,
      userTokenAccount,
      tokenTreasuryVault,
      tokenTreasuryPda,
      tokenProgram: TOKEN_2022_PROGRAM_ID,
      systemProgram: SystemProgram.programId,
      associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
    })
    .rpc();

  return txSig;
}

function signMessage(message: string, keypair: Keypair): string {
  const messageBytes = new TextEncoder().encode(message);
  // nacl.sign.detached uses the full 64-byte secret key (seed + pubkey)
  const signature = nacl.sign.detached(messageBytes, keypair.secretKey);
  return Buffer.from(signature).toString("base64");
}

async function activateToken(
  apiOrigin: string,
  jwt: string,
  body: { txSig: string; walletSignature: string; leagues: number[] }
): Promise<string> {
  const resp = await axios.post(`${apiOrigin}/api/token/activate`, body, {
    headers: { Authorization: `Bearer ${jwt}` },
  });
  // API returns token as a plain string or as { token: "..." }
  const token = typeof resp.data === "string" ? resp.data : resp.data?.token;
  if (!token) {
    throw new Error(`/api/token/activate returned no token: ${JSON.stringify(resp.data)}`);
  }
  return token;
}

// ── Helpers ───────────────────────────────────────────────────────────────────

function loadKeypair(filePath: string): Keypair {
  try {
    const raw = fs.readFileSync(filePath, "utf-8");
    const bytes = JSON.parse(raw);
    return Keypair.fromSecretKey(new Uint8Array(bytes));
  } catch (e) {
    console.error(`Failed to load keypair from ${filePath}: ${e}`);
    console.error("Generate one with: solana-keygen new --outfile ~/.config/solana/id.json");
    process.exit(1);
  }
}

// ── Run ───────────────────────────────────────────────────────────────────────

main().catch((e) => {
  console.error("\n❌ Error:", e?.response?.data ?? e?.message ?? e);
  process.exit(1);
});
