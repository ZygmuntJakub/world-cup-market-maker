import type { TapeEvent, TapeKind } from '../types'

const KIND_STYLE: Partial<Record<TapeKind, string>> = {
  goal: 'text-emerald-300',
  finalised: 'text-neutral-200',
  settlement: 'text-emerald-400',
  verified: 'text-emerald-400',
  verify_failed: 'text-amber-400',
  fill_rejected: 'text-red-400',
  notarised: 'text-sky-400',
  venue_shock: 'text-amber-300',
}

/** Latest headline events, newest first, in one quiet strip. */
export function AlertTicker({ alerts }: { alerts: TapeEvent[] }) {
  if (alerts.length === 0) return null
  return (
    <div className="flex items-center gap-6 overflow-x-auto whitespace-nowrap border-b border-neutral-800 bg-neutral-900/40 px-6 py-1.5 text-[11px] tabular-nums">
      {alerts.slice(0, 8).map((a, i) => (
        <span key={`${a.fixture_id}-${a.timestamp_ms}-${i}`} className="flex items-center gap-1.5">
          <span className="text-neutral-600">{a.label.replaceAll('_', ' ')}</span>
          <span className={KIND_STYLE[a.kind] ?? 'text-neutral-400'}>{a.detail}</span>
        </span>
      ))}
    </div>
  )
}
