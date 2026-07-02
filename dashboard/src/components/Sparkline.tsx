// Danger-meter sparkline — the volatility signal behind spread widening.
// Same validated line hue as the equity curve.
const LINE = '#0d9668'

export function DangerSparkline({ samples }: { samples: number[] }) {
  if (samples.length < 3) return null
  const w = 96
  const h = 20
  const max = Math.max(1.5, ...samples)
  const pts = samples
    .map((s, i) => {
      const x = (i / (samples.length - 1)) * w
      const y = h - 2 - (s / max) * (h - 4)
      return `${x.toFixed(1)},${y.toFixed(1)}`
    })
    .join(' ')
  const latest = samples[samples.length - 1]

  return (
    <span
      className="inline-flex items-center gap-1.5"
      title={`danger meter ${latest.toFixed(2)} — shots/corners pressure widening the spread`}
    >
      <svg width={w} height={h} aria-label="danger meter trend" role="img">
        <polyline points={pts} fill="none" stroke={LINE} strokeWidth="1.5" strokeLinejoin="round" />
      </svg>
      <span className="text-[10px] tabular-nums text-neutral-500">{latest.toFixed(1)}</span>
    </span>
  )
}
