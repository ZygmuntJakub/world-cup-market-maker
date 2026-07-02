import { useDashboardData } from './hooks/useDashboardData'
import { PortfolioBar } from './components/PortfolioBar'
import { FixtureCard } from './components/FixtureCard'
import { EquityCurve, SettledMatchesTable } from './components/EquityCurve'
import type { DashboardFixture } from './types'

// Live matches first, then upcoming, then ended — so the fixtures you
// actually care about right now aren't buried among stale, finished ones.
function fixtureSortKey(f: DashboardFixture): number {
  if (f.stale) return 2
  if (f.in_running) return 0
  return 1
}

function sortFixtures(fixtures: DashboardFixture[]): DashboardFixture[] {
  return [...fixtures].sort((a, b) => {
    const key = fixtureSortKey(a) - fixtureSortKey(b)
    return key !== 0 ? key : a.label.localeCompare(b.label)
  })
}

function App() {
  const { data, error, lastUpdated } = useDashboardData()

  return (
    <div className="min-h-screen bg-neutral-950 text-neutral-200">
      <header className="flex items-center justify-between border-b border-neutral-800 bg-neutral-900/60 px-6 py-3.5">
        <h1 className="text-sm font-semibold tracking-wide text-neutral-100">
          World Cup Market Maker <span className="font-normal text-neutral-500">— TxLINE live</span>
        </h1>
        <div className={`text-xs ${error ? 'text-red-400' : 'text-neutral-500'}`}>
          {error
            ? `connection lost: ${error}`
            : lastUpdated
              ? `live — updated ${lastUpdated.toLocaleTimeString()}`
              : 'connecting…'}
        </div>
      </header>

      {data && <PortfolioBar data={data} />}
      {data && <EquityCurve data={data} />}

      {data && data.fixtures.length === 0 && (
        <div className="p-10 text-center text-neutral-500">
          No fixtures seen yet — waiting for the first TxLINE odds event.
        </div>
      )}

      {data && data.fixtures.length > 0 && (
        <div className="grid grid-cols-[repeat(auto-fill,minmax(340px,1fr))] gap-4 p-6">
          {sortFixtures(data.fixtures).map((f) => (
            <FixtureCard key={f.fixture_id} fixture={f} />
          ))}
        </div>
      )}

      {data && <SettledMatchesTable data={data} />}
    </div>
  )
}

export default App
