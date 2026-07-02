import { useEffect, useRef, useState } from 'react'
import { fetchDashboardData } from '../api'
import type { DashboardData } from '../types'

const POLL_FALLBACK_MS = 2000
const SSE_RETRY_MS = 10_000

/**
 * Live dashboard state, pushed over SSE (`/dashboard-stream`). If the
 * stream can't be established it falls back to 2s polling and periodically
 * retries SSE — behaviour degrades, never breaks.
 */
export function useDashboardData() {
  const [data, setData] = useState<DashboardData | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [lastUpdated, setLastUpdated] = useState<Date | null>(null)
  const [live, setLive] = useState(false)
  const pollTimer = useRef<ReturnType<typeof setInterval> | null>(null)

  useEffect(() => {
    let cancelled = false
    let source: EventSource | null = null
    let retryTimer: ReturnType<typeof setTimeout> | null = null

    function stopPolling() {
      if (pollTimer.current) {
        clearInterval(pollTimer.current)
        pollTimer.current = null
      }
    }

    async function pollTick() {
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

    function startPolling() {
      if (pollTimer.current) return
      pollTick()
      pollTimer.current = setInterval(pollTick, POLL_FALLBACK_MS)
    }

    function connect() {
      source = new EventSource('/dashboard-stream')
      source.onmessage = (ev) => {
        if (cancelled) return
        try {
          setData(JSON.parse(ev.data) as DashboardData)
          setError(null)
          setLastUpdated(new Date())
          setLive(true)
          stopPolling()
        } catch {
          /* malformed frame — keep the previous state */
        }
      }
      source.onerror = () => {
        if (cancelled) return
        setLive(false)
        source?.close()
        source = null
        startPolling()
        retryTimer = setTimeout(connect, SSE_RETRY_MS)
      }
    }

    connect()
    return () => {
      cancelled = true
      source?.close()
      if (retryTimer) clearTimeout(retryTimer)
      stopPolling()
    }
  }, [])

  return { data, error, lastUpdated, live }
}
