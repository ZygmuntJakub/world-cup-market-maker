import type { DashboardFixture, FixturePosition, LegQuote, PositionLeg } from '../types'
import { DangerSparkline } from './Sparkline'

const PHASE_DOT: Record<string, string> = {
  Regular: 'bg-emerald-500',
  ExtraTime: 'bg-amber-500',
  Penalties: 'bg-red-500',
}

const LEG_NAMES: Array<[keyof FixturePosition & keyof NonNullable<DashboardFixture['quote']>, string]> = [
  ['home', 'Home'],
  ['draw', 'Draw'],
  ['away', 'Away'],
  ['over_25', 'Over 2.5'],
  ['under_25', 'Under 2.5'],
]

function LegRow({ name, leg }: { name: string; leg: LegQuote }) {
  return (
    <tr>
      <td className="py-0.5 pr-2 text-left text-neutral-400">{name}</td>
      <td className="py-0.5 px-2 text-right">{leg.fair_prob.toFixed(3)}</td>
      <td className="py-0.5 px-2 text-right text-emerald-400">
        {leg.bid_prob.toFixed(3)} / {leg.bid_odds.toFixed(2)}
      </td>
      <td className="py-0.5 pl-2 text-right text-red-400">
        {leg.ask_prob.toFixed(3)} / {leg.ask_odds.toFixed(2)}
      </td>
    </tr>
  )
}

function PositionRow({ name, leg }: { name: string; leg: PositionLeg }) {
  if (leg.fill_count === 0) return null
  const long = leg.net_stake >= 0
  return (
    <tr>
      <td className="py-0.5 pr-2 text-left text-neutral-400">{name}</td>
      <td className="py-0.5 px-2 text-right text-neutral-400">{leg.fill_count}</td>
      <td className={`py-0.5 px-2 text-right ${long ? 'text-emerald-400' : 'text-red-400'}`}>
        {long ? 'Long' : 'Short'} {Math.abs(leg.net_stake).toFixed(2)}
      </td>
      <td className="py-0.5 pl-2 text-right text-neutral-400">{leg.avg_prob.toFixed(3)}</td>
    </tr>
  )
}

function VerificationBadge({ fixture }: { fixture: DashboardFixture }) {
  const v = fixture.verification
  if (!v) return null
  if (v.status === 'verified') {
    return (
      <div className="mt-2 flex items-center gap-1.5 text-[11px] text-emerald-400">
        <span aria-hidden>✓</span>
        score verified on Solana
        <span className="text-neutral-500">&middot; slot {v.slot?.toLocaleString()}</span>
      </div>
    )
  }
  if (v.status === 'failed') {
    return (
      <div className="mt-2 flex items-center gap-1.5 text-[11px] text-amber-400" title={v.reason ?? undefined}>
        <span aria-hidden>⚠</span>
        on-chain verification failed
      </div>
    )
  }
  return (
    <div className="mt-2 flex items-center gap-1.5 text-[11px] text-neutral-500">
      <span className="inline-block h-1.5 w-1.5 animate-pulse rounded-full bg-neutral-500" aria-hidden />
      verifying score on Solana…
    </div>
  )
}

/// Compact cross-venue signal: biggest gap between our fair value and
/// Polymarket's live mid. Amber when it's a tradable-size divergence.
function PolymarketBadge({ fixture }: { fixture: DashboardFixture }) {
  const pm = fixture.polymarket
  const q = fixture.quote
  if (!pm || pm.age_secs > 120 || !q || q.skip) return null
  const edges: Array<[string, number]> = [
    ['Home', q.home.fair_prob - pm.home],
    ['Draw', q.draw.fair_prob - pm.draw],
    ['Away', q.away.fair_prob - pm.away],
  ]
  const [leg, edge] = edges.reduce((a, b) => (Math.abs(b[1]) > Math.abs(a[1]) ? b : a))
  const big = Math.abs(edge) >= 0.03
  return (
    <div className={`mb-2 text-[11px] tabular-nums ${big ? 'text-amber-300' : 'text-neutral-500'}`}>
      Polymarket Δ {edge >= 0 ? '+' : ''}{(edge * 100).toFixed(1)}¢ {leg}
      {big && ' — venue mispriced vs TxLINE fair'}
    </div>
  )
}

function skipReason(fixture: DashboardFixture): string {
  if (fixture.finished) return 'full time — result settled'
  if (fixture.stale) return 'match ended — no updates for a while'
  if (!fixture.in_running) return 'not quoting — match hasn’t started yet'
  if (fixture.phase === 'ExtraTime') return '90′ markets resolved (draw) — extra time not quoted'
  if (fixture.phase === 'Penalties') return '90′ markets resolved (draw) — shootout not quoted'
  return 'not quoting — no market data yet'
}

export function FixtureCard({ fixture, onSelect }: { fixture: DashboardFixture; onSelect?: () => void }) {
  const { quote, stale, position } = fixture
  const hasPosition = position !== null && position.total_fills > 0

  return (
    <div
      className={`cursor-pointer rounded-lg border border-neutral-800 bg-neutral-900/60 p-4 transition-colors hover:border-neutral-600 ${stale ? 'opacity-40' : ''}`}
      onClick={onSelect}
      role="button"
      title="Open trader view — tape, spread breakdown, outcome risk"
    >
      <div className="mb-2.5 flex items-baseline justify-between">
        <span className="flex items-center gap-1.5 text-sm font-semibold text-neutral-100">
          <span className={`inline-block h-1.5 w-1.5 rounded-full ${stale ? 'bg-neutral-600' : (PHASE_DOT[fixture.phase] ?? 'bg-neutral-500')}`} />
          {fixture.label}
        </span>
        <span className="tabular-nums text-xs text-neutral-500">
          {fixture.minute}&prime; &nbsp; {fixture.home_goals}-{fixture.away_goals} &nbsp; {fixture.phase}
        </span>
      </div>

      {fixture.in_running && !stale && fixture.danger_history.length > 2 && (
        <div className="mb-2 flex items-center gap-2 text-[10px] uppercase tracking-wide text-neutral-600">
          danger
          <DangerSparkline samples={fixture.danger_history} />
        </div>
      )}

      <PolymarketBadge fixture={fixture} />

      {quote && !quote.skip && !stale ? (
        <>
          <table className="w-full tabular-nums text-xs">
            <thead>
              <tr className="text-neutral-500">
                <th className="pr-2 text-left font-normal">Leg</th>
                <th className="px-2 text-right font-normal">Fair</th>
                <th className="px-2 text-right font-normal">Bid</th>
                <th className="pl-2 text-right font-normal">Ask</th>
              </tr>
            </thead>
            <tbody>
              {LEG_NAMES.map(([key, name]) => <LegRow key={key} name={name} leg={quote[key]} />)}
            </tbody>
          </table>
          <div className="mt-2 text-[11px] text-neutral-500">
            spread {(quote.half_spread * 200).toFixed(1)}% &middot; max loss {fixture.max_loss_usdc.toFixed(2)} USDC
            {fixture.position && fixture.position.total_fills > 0 && (
              <>
                {' '}&middot; unrealized{' '}
                <span className={fixture.unrealized_pnl_usdc >= 0 ? 'text-emerald-400' : 'text-red-400'}>
                  {fixture.unrealized_pnl_usdc >= 0 ? '+' : ''}{fixture.unrealized_pnl_usdc.toFixed(2)} USDC
                </span>
              </>
            )}
          </div>
        </>
      ) : (
        <div className="py-2 text-xs text-neutral-500">{skipReason(fixture)}</div>
      )}

      <VerificationBadge fixture={fixture} />

      {hasPosition && (
        <>
          <div className="mb-1 mt-3 text-[11px] uppercase tracking-wide text-neutral-500">
            Your position &middot; {position!.total_fills} trades
          </div>
          <table className="w-full tabular-nums text-xs">
            <thead>
              <tr className="text-neutral-500">
                <th className="pr-2 text-left font-normal">Leg</th>
                <th className="px-2 text-right font-normal">Trades</th>
                <th className="px-2 text-right font-normal">Net</th>
                <th className="pl-2 text-right font-normal">Avg</th>
              </tr>
            </thead>
            <tbody>
              {LEG_NAMES.map(([key, name]) => <PositionRow key={key} name={name} leg={position![key]} />)}
            </tbody>
          </table>
        </>
      )}
    </div>
  )
}
