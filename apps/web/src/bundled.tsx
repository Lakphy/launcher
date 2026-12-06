import { RouterProvider } from '@tanstack/react-router'
import { createRoot } from 'react-dom/client'
import { applyThemeChoice, readThemeChoice } from './lib/appearance'
import { getRouter } from './router'
import './styles.css'

// LAN HTTP origins have getRandomValues but lack the secure-context randomUUID.
if (!crypto.randomUUID) {
  crypto.randomUUID = () => {
    const bytes = crypto.getRandomValues(new Uint8Array(16))
    bytes[6] = (bytes[6] & 0x0f) | 0x40
    bytes[8] = (bytes[8] & 0x3f) | 0x80
    const hex = Array.from(bytes, (byte) => byte.toString(16).padStart(2, '0')).join('')
    return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`
  }
}

applyThemeChoice(document.documentElement, readThemeChoice(localStorage), matchMedia('(prefers-color-scheme: dark)').matches)
createRoot(document.getElementById('root')!).render(<RouterProvider router={getRouter()} />)
