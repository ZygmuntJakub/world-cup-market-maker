import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'

// Builds straight into the bot's static/ dir so axum can serve it directly —
// no separate frontend host, same-origin API calls in production.
export default defineConfig({
  plugins: [react(), tailwindcss()],
  build: {
    outDir: '../crates/bot/static',
    emptyOutDir: true,
  },
  server: {
    // `npm run dev` proxies API calls to a locally running bot so there's
    // no CORS friction while iterating on the UI.
    proxy: {
      '/dashboard-data': 'http://localhost:3000',
      '/dashboard-stream': 'http://localhost:3000',
      '/fixtures': 'http://localhost:3000',
      '/positions': 'http://localhost:3000',
      '/health': 'http://localhost:3000',
    },
  },
})
