import { useEffect, useRef, useState } from 'react'
import { fetchDashboardData } from '../api'
import type { DashboardData } from '../types'

const REFRESH_MS = 2000

export function useDashboardData() {
  const [data, setData] = useState<DashboardData | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [lastUpdated, setLastUpdated] = useState<Date | null>(null)
  const timer = useRef<ReturnType<typeof setInterval> | null>(null)

  useEffect(() => {
    let cancelled = false

    async function tick() {
      try {
        const next = await fetchDashboardData()
        if (cancelled) return
        setData(next)
        setError(null)
        setLastUpdated(new Date())
      } catch (e) {
        if (cancelled) return
        setError(e instanceof Error ? e.message : String(e))
      }
    }

    tick()
    timer.current = setInterval(tick, REFRESH_MS)
    return () => {
      cancelled = true
      if (timer.current) clearInterval(timer.current)
    }
  }, [])

  return { data, error, lastUpdated }
}
