import type { DashboardData, FixtureTape } from './types'

export async function fetchDashboardData(): Promise<DashboardData> {
  const resp = await fetch('/dashboard-data')
  if (!resp.ok) throw new Error(`HTTP ${resp.status}`)
  return resp.json()
}

export async function fetchFixtureTape(fixtureId: number): Promise<FixtureTape> {
  const resp = await fetch(`/fixtures/${fixtureId}/tape`)
  if (!resp.ok) throw new Error(`HTTP ${resp.status}`)
  return resp.json()
}
