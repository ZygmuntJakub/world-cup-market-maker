export interface LegQuote {
  fair_prob: number
  bid_prob: number
  ask_prob: number
  bid_odds: number
  ask_odds: number
}

export interface Quote {
  home: LegQuote
  draw: LegQuote
  away: LegQuote
  over_25: LegQuote
  under_25: LegQuote
  half_spread: number
  skip: boolean
  /// The spread's "why": base × entropy × danger × phase × divergence.
  multipliers: SpreadMultipliers
}

export type MatchPhase = 'Regular' | 'ExtraTime' | 'Penalties'

export interface PositionLeg {
  fill_count: number
  /// Positive = net long (we back this outcome), negative = net short.
  net_stake: number
  avg_prob: number
}

export interface FixturePosition {
  total_fills: number
  home: PositionLeg
  draw: PositionLeg
  away: PositionLeg
  over_25: PositionLeg
  under_25: PositionLeg
}

export interface SpreadMultipliers {
  entropy: number
  danger: number
  phase: number
  divergence: number
  /// Polymarket repriced sharply while our fair sat still — defensive widening.
  venue_shock: number
  total: number
}

export type TapeKind =
  | 'goal' | 'card' | 'kickoff' | 'phase' | 'penalty' | 'finalised'
  | 'fill' | 'fill_rejected' | 'settlement' | 'verified' | 'verify_failed'
  | 'notarised' | 'venue_shock'

export interface TapeEvent {
  fixture_id: number
  label: string
  timestamp_ms: number
  minute: number
  home_goals: number
  away_goals: number
  kind: TapeKind
  detail: string
}

export interface OutcomeCell {
  result: 'Home' | 'Draw' | 'Away'
  over25: boolean
  pnl_usdc: number
}

export interface FixtureTape {
  fixture_id: number
  label: string
  tape: TapeEvent[]
  outcome_matrix: OutcomeCell[]
  quote_uptime_pct: number | null
  quoting_ms: number
  inplay_ms: number
}

export interface SettledMatch {
  fixture_id: number
  label: string
  home_goals: number
  away_goals: number
  /// Winning 1X2 leg: "Home" | "Draw" | "Away".
  result: string
  trades: number
  realized_pnl_usdc: number
  capital_after_usdc: number
  timestamp_ms: number
  /// Devnet tx signature of the track-record memo, once notarized.
  notary_tx: string | null
}

export interface DashboardFixture {
  fixture_id: number
  label: string
  minute: number
  home_goals: number
  away_goals: number
  phase: MatchPhase
  in_running: boolean
  /// No new event in a while — most likely the match ended.
  stale: boolean
  /// TxLINE sent game_finalised — result official, book settled.
  finished: boolean
  /// On-chain audit of the settled score against the Merkle root TxODDS
  /// anchors on Solana. Null until the fixture finishes.
  verification: {
    status: 'pending' | 'verified' | 'failed'
    slot: number | null
    reason: string | null
  } | null
  /// Rolling danger-meter samples (oldest first) — the volatility signal
  /// behind spread widening.
  danger_history: number[]
  /// Live Polymarket midpoints for the same match — the real-venue
  /// benchmark our fair value is compared against.
  polymarket: {
    home: number
    draw: number
    away: number
    age_secs: number
  } | null
  /// TxLINE's de-vigged 1X2 consensus — the line our model calibrates to.
  txline: {
    home: number
    draw: number
    away: number
  } | null
  quote: Quote | null
  max_loss_usdc: number
  /// Mark-to-market P&L at the current fair value.
  unrealized_pnl_usdc: number
  position: FixturePosition | null
}

export interface DashboardData {
  fixtures: DashboardFixture[]
  capital_usdc: number
  /// The equity curve's origin.
  capital_start_usdc: number
  realized_pnl_usdc: number
  unrealized_pnl_usdc: number
  exposure_pct: number
  /// The configured worst-case exposure cap — headroom = cap − current.
  max_exposure_pct: number
  /// Settled matches in settlement order — capital_after over these is
  /// the portfolio's equity curve.
  history: SettledMatch[]
  /// Latest headline events, newest first — the alert ticker.
  alerts: TapeEvent[]
}
