import { useMemo, useState } from 'react'
import type { DashboardData, SettledMatch } from '../types'

// Line color validated against the dark surface (dataviz six checks:
// lightness band, chroma, contrast) — do not lighten without re-checking.
const LINE = '#0d9668'

const W = 640
const H = 180
const PAD = { top: 16, right: 108, bottom: 20, left: 52 }

interface Point {
  x: number
  y: number
  match: SettledMatch | null // null = the starting-capital origin
  capital: number
}

function usd(n: number): string {
  return n.toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: 2 })
}

/** Capital over settled matches — the portfolio's track record. */
export function EquityCurve({ data }: { data: DashboardData }) {
  const [hover, setHover] = useState<Point | null>(null)

  const points: Point[] = useMemo(() => {
    const capitals = [data.capital_start_usdc, ...data.history.map((h) => h.capital_after_usdc)]
    const min = Math.min(...capitals)
    const max = Math.max(...capitals)
    const span = Math.max(max - min, 1)
    const innerW = W - PAD.left - PAD.right
    const innerH = H - PAD.top - PAD.bottom
    const n = capitals.length
    return capitals.map((c, i) => ({
      x: PAD.left + (n === 1 ? 0 : (i / (n - 1)) * innerW),
      y: PAD.top + innerH - ((c - min) / span) * innerH,
      match: i === 0 ? null : data.history[i - 1],
      capital: c,
    }))
  }, [data])

  if (data.history.length === 0) return null

  const startY = points[0].y
  const last = points[points.length - 1]
  const path = points.map((p, i) => `${i === 0 ? 'M' : 'L'}${p.x.toFixed(1)},${p.y.toFixed(1)}`).join(' ')
  const area = `${path} L${last.x.toFixed(1)},${H - PAD.bottom} L${points[0].x.toFixed(1)},${H - PAD.bottom} Z`

  function onMove(e: React.MouseEvent<SVGSVGElement>) {
    const rect = e.currentTarget.getBoundingClientRect()
    const mx = ((e.clientX - rect.left) / rect.width) * W
    let best = points[0]
    for (const p of points) if (Math.abs(p.x - mx) < Math.abs(best.x - mx)) best = p
    setHover(best)
  }

  return (
    <div className="border-b border-neutral-800 bg-neutral-900/40 px-6 py-4">
      <div className="mb-1 flex items-baseline justify-between">
        <h2 className="text-[11px] uppercase tracking-wide text-neutral-500">
          Equity curve · {data.history.length} settled {data.history.length === 1 ? 'match' : 'matches'}
        </h2>
        {hover && (
          <div className="tabular-nums text-xs text-neutral-300">
            {hover.match
              ? <>{hover.match.label} · {hover.match.home_goals}-{hover.match.away_goals} ·{' '}
                <span className={hover.match.realized_pnl_usdc >= 0 ? 'text-emerald-400' : 'text-red-400'}>
                  {hover.match.realized_pnl_usdc >= 0 ? '+' : ''}{usd(hover.match.realized_pnl_usdc)}
                </span> · {usd(hover.capital)} USDC</>
              : <>starting capital · {usd(hover.capital)} USDC</>}
          </div>
        )}
      </div>
      <svg
        viewBox={`0 0 ${W} ${H}`}
        className="w-full"
        role="img"
        aria-label="Capital in USDC after each settled match"
        onMouseMove={onMove}
        onMouseLeave={() => setHover(null)}
      >
        {/* starting-capital reference line */}
        <line x1={PAD.left} x2={W - PAD.right} y1={startY} y2={startY}
          stroke="#404040" strokeDasharray="3 4" strokeWidth="1" />
        <text x={PAD.left - 6} y={startY + 3} textAnchor="end" fontSize="10" fill="#737373" className="tabular-nums">
          {usd(points[0].capital)}
        </text>

        <path d={area} fill={LINE} opacity="0.08" />
        <path d={path} fill="none" stroke={LINE} strokeWidth="2" strokeLinejoin="round" />

        {points.map((p, i) => (
          <circle key={i} cx={p.x} cy={p.y}
            r={hover === p ? 4.5 : 2.5}
            fill={LINE} stroke="#171717" strokeWidth="1.5" />
        ))}

        {/* direct label: current capital at the last point */}
        <text x={last.x + 8} y={last.y + 3} fontSize="11" fill="#d4d4d4" className="tabular-nums" fontWeight="600">
          {usd(last.capital)} USDC
        </text>

        {hover && (
          <line x1={hover.x} x2={hover.x} y1={PAD.top} y2={H - PAD.bottom}
            stroke="#525252" strokeWidth="1" strokeDasharray="2 3" />
        )}
      </svg>
    </div>
  )
}

/** Table view of the same data — settled matches with P&L and verification. */
export function SettledMatchesTable({ data }: { data: DashboardData }) {
  if (data.history.length === 0) return null
  const verificationOf = (fixtureId: number) =>
    data.fixtures.find((f) => f.fixture_id === fixtureId)?.verification ?? null

  return (
    <div className="border-b border-neutral-800 bg-neutral-900/40 px-6 py-4">
      <h2 className="mb-2 text-[11px] uppercase tracking-wide text-neutral-500">Settled matches</h2>
      <div className="overflow-x-auto">
        <table className="w-full tabular-nums text-xs">
          <thead>
            <tr className="text-neutral-500">
              <th className="pr-3 text-left font-normal">Match</th>
              <th className="px-3 text-right font-normal">Final</th>
              <th className="px-3 text-right font-normal">Result</th>
              <th className="px-3 text-right font-normal">Trades</th>
              <th className="px-3 text-right font-normal">Realized P&L</th>
              <th className="px-3 text-right font-normal">Capital after</th>
              <th className="pl-3 text-left font-normal">On-chain</th>
            </tr>
          </thead>
          <tbody>
            {data.history.map((m) => {
              const v = verificationOf(m.fixture_id)
              return (
                <tr key={m.fixture_id} className="border-t border-neutral-800/60">
                  <td className="py-1 pr-3 text-left text-neutral-300">{m.label}</td>
                  <td className="px-3 text-right text-neutral-400">{m.home_goals}-{m.away_goals}</td>
                  <td className="px-3 text-right text-neutral-400">{m.result}</td>
                  <td className="px-3 text-right text-neutral-400">{m.trades}</td>
                  <td className={`px-3 text-right ${m.realized_pnl_usdc >= 0 ? 'text-emerald-400' : 'text-red-400'}`}>
                    {m.realized_pnl_usdc >= 0 ? '+' : ''}{usd(m.realized_pnl_usdc)}
                  </td>
                  <td className="px-3 text-right text-neutral-300">{usd(m.capital_after_usdc)}</td>
                  <td className="py-1 pl-3 text-left">
                    {v?.status === 'verified' && (
                      <span className="text-emerald-400" title={`slot ${v.slot?.toLocaleString()}`}>✓ verified</span>
                    )}
                    {v?.status === 'pending' && <span className="text-neutral-500">verifying…</span>}
                    {v?.status === 'failed' && (
                      <span className="text-amber-400" title={v.reason ?? undefined}>⚠ failed</span>
                    )}
                    {!v && <span className="text-neutral-600">—</span>}
                    {m.notary_tx && (
                      <a
                        href={`https://explorer.solana.com/tx/${m.notary_tx}?cluster=devnet`}
                        target="_blank" rel="noreferrer"
                        className="ml-2 text-sky-400 hover:underline"
                        title="Track-record memo on devnet — chained hash of the settlement history"
                      >⛓ notarized</a>
                    )}
                  </td>
                </tr>
              )
            })}
          </tbody>
        </table>
      </div>
    </div>
  )
}
