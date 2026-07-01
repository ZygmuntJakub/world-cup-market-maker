import type { DashboardData } from './types'

export async function fetchDashboardData(): Promise<DashboardData> {
  const resp = await fetch('/dashboard-data')
  if (!resp.ok) throw new Error(`HTTP ${resp.status}`)
  return resp.json()
}
