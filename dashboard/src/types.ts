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
  /// Settled matches in settlement order — capital_after over these is
  /// the portfolio's equity curve.
  history: SettledMatch[]
}
