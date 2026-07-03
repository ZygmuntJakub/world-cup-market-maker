import { useEffect, useState } from 'react'
import { fetchFixtureTape } from '../api'
import type { DashboardFixture, FixtureTape, TapeEvent, TapeKind } from '../types'

const KIND_ICON: Record<TapeKind, string> = {
  goal: '⚽',
  card: '🟨',
  kickoff: '▶',
  phase: '⏱',
  penalty: '⊙',
  finalised: '⏹',
  fill: '⇄',
  fill_rejected: '⛔',
  settlement: '∑',
  verified: '✓',
  verify_failed: '⚠',
}

const KIND_CLASS: Partial<Record<TapeKind, string>> = {
  goal: 'text-emerald-300 font-semibold',
  card: 'text-amber-300',
  fill: 'text-neutral-300',
  fill_rejected: 'text-red-400',
  settlement: 'text-emerald-400 font-semibold',
  verified: 'text-emerald-400',
  verify_failed: 'text-amber-400',
  finalised: 'text-neutral-200 font-semibold',
}

function TapeRow({ e }: { e: TapeEvent }) {
  return (
    <div className="flex items-baseline gap-2 border-t border-neutral-800/60 py-1 text-xs">
      <span className="w-9 shrink-0 text-right tabular-nums text-neutral-500">{e.minute}&prime;</span>
      <span className="w-4 shrink-0 text-center" aria-hidden>{KIND_ICON[e.kind]}</span>
      <span className={KIND_CLASS[e.kind] ?? 'text-neutral-400'}>{e.detail}</span>
    </div>
  )
}

function Multiplier({ name, value }: { name: string; value: number }) {
  const active = Math.abs(value - 1) > 0.01
  return (
    <div className={`flex flex-col items-center rounded border px-2 py-1 ${
      active ? 'border-emerald-800/60 bg-emerald-950/30' : 'border-neutral-800 bg-neutral-900/40'
    }`}>
      <span className="text-[10px] uppercase tracking-wide text-neutral-500">{name}</span>
      <span className={`tabular-nums text-sm ${active ? 'text-emerald-300' : 'text-neutral-400'}`}>
        ×{value.toFixed(2)}
      </span>
    </div>
  )
}

/// Our TxLINE-calibrated fair value vs the venue's live midpoints. The gap
/// is a real, measurable mispricing on a market with real money on it.
function PolymarketPanel({ fixture }: { fixture: DashboardFixture }) {
  const pm = fixture.polymarket
  const q = fixture.quote
  if (!pm || pm.age_secs > 120) return null

  const rows: Array<[string, number | null, number]> = [
    ['Home', q && !q.skip ? q.home.fair_prob : null, pm.home],
    ['Draw', q && !q.skip ? q.draw.fair_prob : null, pm.draw],
    ['Away', q && !q.skip ? q.away.fair_prob : null, pm.away],
  ]

  return (
    <div>
      <h3 className="mb-1.5 text-[11px] uppercase tracking-wide text-neutral-500">
        Polymarket · live venue <span className="normal-case text-neutral-600">· {pm.age_secs}s ago</span>
      </h3>
      <table className="w-full tabular-nums text-xs">
        <thead>
          <tr className="text-neutral-500">
            <th className="pr-2 text-left font-normal">Leg</th>
            <th className="px-2 text-right font-normal">Our fair</th>
            <th className="px-2 text-right font-normal">PM mid</th>
            <th className="pl-2 text-right font-normal">Edge</th>
          </tr>
        </thead>
        <tbody>
          {rows.map(([name, fair, mid]) => {
            const edge = fair !== null ? fair - mid : null
            const big = edge !== null && Math.abs(edge) >= 0.03
            return (
              <tr key={name} className="border-t border-neutral-800/60">
                <td className="py-1 pr-2 text-left text-neutral-400">{name}</td>
                <td className="px-2 text-right text-neutral-300">{fair !== null ? fair.toFixed(3) : '—'}</td>
                <td className="px-2 text-right text-neutral-300">{mid.toFixed(3)}</td>
                <td className={`pl-2 text-right ${
                  edge === null ? 'text-neutral-600'
                    : big ? 'font-semibold text-amber-300' : 'text-neutral-400'
                }`}>
                  {edge !== null ? `${edge >= 0 ? '+' : ''}${(edge * 100).toFixed(1)}¢` : '—'}
                </td>
              </tr>
            )
          })}
        </tbody>
      </table>
    </div>
  )
}

function OutcomeMatrix({ tape }: { tape: FixtureTape }) {
  // A settled book has no remaining outcome risk — the matrix is all zeros.
  if (tape.outcome_matrix.length === 0) return null
  if (tape.outcome_matrix.every((c) => Math.abs(c.pnl_usdc) < 0.005)) return null
  const cell = (result: string, over25: boolean) =>
    tape.outcome_matrix.find((c) => c.result === result && c.over25 === over25)
  const max = Math.max(1, ...tape.outcome_matrix.map((c) => Math.abs(c.pnl_usdc)))

  return (
    <div>
      <h3 className="mb-1.5 text-[11px] uppercase tracking-wide text-neutral-500">
        Book P&L by final outcome
      </h3>
      <table className="w-full tabular-nums text-xs">
        <thead>
          <tr className="text-neutral-500">
            <th className="pr-2 text-left font-normal"></th>
            <th className="px-2 text-right font-normal">Under 2.5</th>
            <th className="px-2 text-right font-normal">Over 2.5</th>
          </tr>
        </thead>
        <tbody>
          {(['Home', 'Draw', 'Away'] as const).map((r) => (
            <tr key={r} className="border-t border-neutral-800/60">
              <td className="py-1 pr-2 text-left text-neutral-400">{r}</td>
              {[false, true].map((over) => {
                const c = cell(r, over)
                if (!c) return <td key={String(over)} />
                const pos = c.pnl_usdc >= 0
                // Opacity encodes magnitude; sign carries the diverging hue.
                const alpha = 0.08 + 0.30 * (Math.abs(c.pnl_usdc) / max)
                return (
                  <td key={String(over)} className="px-2 py-1 text-right">
                    <span
                      className={`inline-block w-full rounded px-1.5 py-0.5 ${pos ? 'text-emerald-300' : 'text-red-300'}`}
                      style={{ backgroundColor: pos ? `rgba(13,150,104,${alpha})` : `rgba(190,50,60,${alpha})` }}
                    >
                      {pos ? '+' : ''}{c.pnl_usdc.toFixed(2)}
                    </span>
                  </td>
                )
              })}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  )
}

export function FixtureDrawer({
  fixture,
  onClose,
  refreshKey,
}: {
  fixture: DashboardFixture
  onClose: () => void
  /// Changes on every SSE frame — cheap signal to refetch the tape.
  refreshKey: number
}) {
  const [tape, setTape] = useState<FixtureTape | null>(null)

  useEffect(() => {
    let cancelled = false
    fetchFixtureTape(fixture.fixture_id)
      .then((t) => { if (!cancelled) setTape(t) })
      .catch(() => { /* keep the previous tape on transient errors */ })
    return () => { cancelled = true }
  }, [fixture.fixture_id, refreshKey])

  const m = fixture.quote?.multipliers

  return (
    <>
      <div className="fixed inset-0 z-40 bg-black/50" onClick={onClose} />
      <aside className="fixed right-0 top-0 z-50 flex h-full w-full max-w-md flex-col border-l border-neutral-800 bg-neutral-950 shadow-2xl">
        <header className="flex items-baseline justify-between border-b border-neutral-800 px-5 py-3.5">
          <div>
            <h2 className="text-sm font-semibold text-neutral-100">{fixture.label}</h2>
            <div className="mt-0.5 text-xs tabular-nums text-neutral-500">
              {fixture.minute}&prime; · {fixture.home_goals}-{fixture.away_goals} · {fixture.phase}
              {tape?.quote_uptime_pct != null && (
                <> · quoted {(tape.quote_uptime_pct * 100).toFixed(0)}% of in-play time</>
              )}
            </div>
          </div>
          <button
            onClick={onClose}
            className="rounded px-2 py-1 text-neutral-500 hover:bg-neutral-800 hover:text-neutral-200"
            aria-label="Close"
          >
            ✕
          </button>
        </header>

        <div className="flex-1 space-y-5 overflow-y-auto px-5 py-4">
          {m && !fixture.quote?.skip && (
            <div>
              <h3 className="mb-1.5 text-[11px] uppercase tracking-wide text-neutral-500">
                Why this spread · {(2 * (fixture.quote?.half_spread ?? 0) * 100).toFixed(1)}%
              </h3>
              <div className="grid grid-cols-4 gap-1.5">
                <Multiplier name="entropy" value={m.entropy} />
                <Multiplier name="danger" value={m.danger} />
                <Multiplier name="phase" value={m.phase} />
                <Multiplier name="diverge" value={m.divergence} />
              </div>
            </div>
          )}

          <PolymarketPanel fixture={fixture} />

          {tape && <OutcomeMatrix tape={tape} />}

          <div>
            <h3 className="mb-1 text-[11px] uppercase tracking-wide text-neutral-500">
              Tape · match events &amp; our trades
            </h3>
            {tape && tape.tape.length > 0 ? (
              <div className="max-h-full">
                {[...tape.tape].reverse().map((e, i) => <TapeRow key={i} e={e} />)}
              </div>
            ) : (
              <div className="py-2 text-xs text-neutral-600">nothing on the tape yet</div>
            )}
          </div>
        </div>
      </aside>
    </>
  )
}
