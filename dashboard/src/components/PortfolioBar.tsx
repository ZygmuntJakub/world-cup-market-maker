import type { DashboardData } from '../types'

function exposureColor(pct: number): string {
  if (pct >= 0.2) return 'text-red-400'
  if (pct >= 0.1) return 'text-amber-400'
  return 'text-emerald-400'
}

function pnlColor(v: number): string {
  return v >= 0 ? 'text-emerald-400' : 'text-red-400'
}

function pnlText(v: number): string {
  return `${v >= 0 ? '+' : ''}${v.toFixed(2)} USDC`
}

export function PortfolioBar({ data }: { data: DashboardData }) {
  const totalPnl = data.realized_pnl_usdc + data.unrealized_pnl_usdc

  return (
    <div className="flex gap-8 border-b border-neutral-800 bg-neutral-900/60 px-6 py-3.5 tabular-nums">
      <Stat label="Capital" value={`${data.capital_usdc.toFixed(2)} USDC`} />
      <Stat label="Total P&L" value={pnlText(totalPnl)} valueClass={pnlColor(totalPnl)} />
      <Stat
        label="Realized"
        value={pnlText(data.realized_pnl_usdc)}
        valueClass={pnlColor(data.realized_pnl_usdc)}
      />
      <Stat
        label="Unrealized"
        value={pnlText(data.unrealized_pnl_usdc)}
        valueClass={pnlColor(data.unrealized_pnl_usdc)}
      />
      <div className="flex flex-col gap-0.5">
        <div className="text-[11px] uppercase tracking-wide text-neutral-500">
          Risk budget · cap {(data.max_exposure_pct * 100).toFixed(0)}%
        </div>
        <div className="flex items-center gap-2">
          <span className={`text-lg font-semibold ${exposureColor(data.exposure_pct)}`}>
            {(data.exposure_pct * 100).toFixed(1)}%
          </span>
          <HeadroomMeter used={data.exposure_pct} cap={data.max_exposure_pct} />
        </div>
      </div>
      <Stat label="Fixtures" value={String(data.fixtures.length)} />
    </div>
  )
}

/// Worst-case exposure vs the configured cap. Yellow from 70% of the cap,
/// red from 90% — matching the engine's RiskConfig thresholds.
function HeadroomMeter({ used, cap }: { used: number; cap: number }) {
  const frac = cap > 0 ? Math.min(used / cap, 1) : 0
  const color = frac >= 0.9 ? 'bg-red-500' : frac >= 0.7 ? 'bg-amber-400' : 'bg-emerald-500'
  return (
    <span
      className="inline-block h-2 w-24 overflow-hidden rounded-full bg-neutral-800"
      title={`${(used * 100).toFixed(1)}% of capital at worst-case risk — cap ${(cap * 100).toFixed(0)}%`}
      role="meter"
      aria-valuemin={0}
      aria-valuemax={1}
      aria-valuenow={frac}
      aria-label="risk budget used"
    >
      <span className={`block h-full ${color}`} style={{ width: `${frac * 100}%` }} />
    </span>
  )
}

function Stat({ label, value, valueClass }: { label: string; value: string; valueClass?: string }) {
  return (
    <div className="flex flex-col gap-0.5">
      <div className="text-[11px] uppercase tracking-wide text-neutral-500">{label}</div>
      <div className={`text-lg font-semibold ${valueClass ?? 'text-neutral-100'}`}>{value}</div>
    </div>
  )
}
