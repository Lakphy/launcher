import * as stylex from '@stylexjs/stylex'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { StrictMode, useEffect } from 'react'
import { createRoot } from 'react-dom/client'
import './styles/base.css'
import 'virtual:launcher-icons.css'
import { LauncherShell } from './components/launcher-shell'
import { LauncherToastRegion } from './components/primitives'
import { useAppearance } from './lib/appearance'
import { DaemonProvider } from './lib/daemon-context'
import { RuntimeProvider } from './lib/runtime-context'
import { darkTheme, lightTheme } from './styles/themes'

installRandomUUIDPolyfill()

const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      staleTime: 15_000,
      retry: 1,
      refetchOnWindowFocus: false,
    },
  },
})

const styles = stylex.create({
  root: {
    width: '100%',
    height: '100%',
    display: 'flex',
    flexDirection: 'column',
    overflow: 'hidden',
  },
})

function AppRoot() {
  const { resolved } = useAppearance()
  const activeTheme = resolved === 'dark' ? darkTheme : lightTheme
  const themeProps = stylex.props(activeTheme)

  // Mirror the StyleX theme class onto <html> so native Top-Layer [popover]
  // and <dialog> overlays also inherit exact monochrome CSS variables.
  useEffect(() => {
    const html = document.documentElement
    const classes = (themeProps.className ?? '').split(/\s+/).filter(Boolean)
    const prev = html.dataset.stylexTheme?.split(/\s+/).filter(Boolean) ?? []
    for (const cls of prev) html.classList.remove(cls)
    for (const cls of classes) html.classList.add(cls)
    html.dataset.stylexTheme = classes.join(' ')
  }, [themeProps.className])

  return (
    <div {...stylex.props(activeTheme, styles.root)}>
      <DaemonProvider>
        <RuntimeProvider>
          <LauncherShell />
          <LauncherToastRegion />
        </RuntimeProvider>
      </DaemonProvider>
    </div>
  )
}

const rootElement = document.getElementById('root')
if (rootElement) {
  createRoot(rootElement).render(
    <StrictMode>
      <QueryClientProvider client={queryClient}>
        <AppRoot />
      </QueryClientProvider>
    </StrictMode>,
  )
}

function installRandomUUIDPolyfill() {
  const c = globalThis.crypto
  if (!c || typeof c.randomUUID === 'function' || typeof c.getRandomValues !== 'function') return
  Object.defineProperty(c, 'randomUUID', {
    value: () => {
      const bytes = c.getRandomValues(new Uint8Array(16))
      bytes[6] = (bytes[6] & 0x0f) | 0x40
      bytes[8] = (bytes[8] & 0x3f) | 0x80
      const hex = Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('')
      return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`
    },
  })
}
