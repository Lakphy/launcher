import { useQueryClient } from '@tanstack/react-query'
import { LauncherClient, LauncherConnectionError } from '@launcher/client'
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useRef,
  useState,
  type ReactNode,
} from 'react'
import {
  clearRememberedLogin,
  readRememberedLogin,
  storeRememberedLogin,
  clearStoredConnection,
  loadStoredConnection,
  storeConnection,
  validateConnectionConfig,
  type ConnectionConfig,
} from './connection'
import { translate, useI18n } from './i18n'

export const bundledWebUI = import.meta.env.MODE === 'bundled'

export type ConnectionPhase =
  | 'booting'
  | 'disconnected'
  | 'connecting'
  | 'connected'
  | 'error'

interface DaemonContextValue {
  client: LauncherClient | null
  config: ConnectionConfig | null
  phase: ConnectionPhase
  error: string | null
  connect: (config: ConnectionConfig) => Promise<void>
  reconnect: () => Promise<void>
  disconnect: () => void
  forget: () => void
}

const DaemonContext = createContext<DaemonContextValue | null>(null)

export function DaemonProvider({ children }: { children: ReactNode }) {
  const { locale } = useI18n()
  const queryClient = useQueryClient()
  const [client, setClient] = useState<LauncherClient | null>(null)
  const [config, setConfig] = useState<ConnectionConfig | null>(null)
  const [phase, setPhase] = useState<ConnectionPhase>('booting')
  const [error, setError] = useState<string | null>(null)
  const generation = useRef(0)
  const bootstrapped = useRef(false)

  const open = useCallback(
    async (candidate: ConnectionConfig, resume = false) => {
      const normalized = bundledWebUI
        ? { address: window.location.origin.replace(/^http/, 'ws'), token: candidate.token, remember: candidate.remember }
        : validateConnectionConfig(candidate, (key) => translate(locale, key))
      const attempt = ++generation.current
      client?.disconnect()
      queryClient.clear()
      setPhase('connecting')
      setError(null)
      setConfig(bundledWebUI ? { ...normalized, token: '' } : normalized)

      const webLogin = bundledWebUI ? (resume ? 'resume' : normalized.remember ? 'remember' : 'password') : undefined
      const next = new LauncherClient({
        address: normalized.address,
        token: normalized.token,
        webLogin,
      })
      setClient(next)
      try {
        await next.connect()
        if (generation.current !== attempt) {
          next.disconnect()
          return
        }
        if (!bundledWebUI) {
          storeConnection(normalized)
        } else if (webLogin === 'remember' && next.rememberedSession) {
          try {
            storeRememberedLogin(next.rememberedSession)
          } catch {
            next.disconnect()
            throw new Error(translate(locale, 'web.remember_unavailable'))
          }
        } else if (webLogin === 'password') {
          clearRememberedLogin()
        }
        setPhase('connected')
      } catch (cause) {
        if (generation.current !== attempt) return
        const rejected = cause instanceof LauncherConnectionError && cause.kind === 'rejected'
        if (resume && rejected && readRememberedLogin() === normalized.token) clearRememberedLogin()
        const message = bundledWebUI && rejected
          ? translate(locale, resume ? 'web.remember_expired' : 'daemon.web_login_failed')
          : cause instanceof Error ? cause.message : String(cause)
        setError(message)
        setPhase('error')
        throw new Error(message, { cause })
      }
    },
    [client, locale, queryClient],
  )

  useEffect(() => {
    if (bootstrapped.current) return
    bootstrapped.current = true
    const remembered = bundledWebUI ? readRememberedLogin() : null
    if (remembered) {
      void open({ address: '', token: remembered, remember: true }, true).catch(() => {})
      return
    }
    const stored = bundledWebUI ? null : loadStoredConnection()
    if (!stored) {
      setPhase('disconnected')
      return
    }
    void open(stored).catch(() => {})
    // Storage is read once at browser startup.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  useEffect(() => {
    if (!client || phase !== 'connected') return
    const unsubscribeTaskState = client.subscribeTaskState(() => {
      if (!config) return
      void queryClient.invalidateQueries({
        queryKey: ['daemon', config.address, 'task-state'],
      })
    })
    const unsubscribeSettings = client.subscribeSettingsChanges(() => {
      if (!config) return
      void queryClient.invalidateQueries({
        queryKey: ['daemon', config.address, 'settings'],
      })
      void queryClient.invalidateQueries({
        queryKey: ['daemon', config.address, 'quota-history'],
      })
    })
    const unsubscribeQuota = client.subscribeQuotaUpdates((provider) => {
      if (!config) return
      void queryClient.invalidateQueries({
        queryKey: ['daemon', config.address, 'plan-usage', provider],
      })
      void queryClient.invalidateQueries({
        queryKey: ['daemon', config.address, 'quota-history'],
      })
    })
    const timer = window.setInterval(() => {
      if (!client.connected) {
        setError(translate(locale, 'web.daemon_connection_closed'))
        setPhase('error')
      }
    }, 1_000)
    return () => {
      unsubscribeTaskState()
      unsubscribeSettings()
      unsubscribeQuota()
      window.clearInterval(timer)
    }
  }, [client, config, locale, phase, queryClient])

  const reconnect = useCallback(async () => {
    if (!client || !config) throw new Error(translate(locale, 'web.daemon_not_configured'))
    setPhase('connecting')
    setError(null)
    try {
      await client.connect()
      setPhase('connected')
      void queryClient.invalidateQueries()
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause))
      setPhase('error')
      throw cause
    }
  }, [client, config, locale, queryClient])

  const disconnect = useCallback(() => {
    ++generation.current
    if (bundledWebUI) {
      clearRememberedLogin()
      setClient(null)
      setConfig(null)
    }
    client?.disconnect()
    setPhase('disconnected')
    setError(null)
    queryClient.clear()
  }, [client, queryClient])

  const forget = useCallback(() => {
    disconnect()
    clearStoredConnection()
    setClient(null)
    setConfig(null)
  }, [disconnect])

  useEffect(() => () => client?.disconnect(), [client])

  const value: DaemonContextValue = {
    client,
    config,
    phase,
    error,
    connect: open,
    reconnect,
    disconnect,
    forget,
  }

  return <DaemonContext.Provider value={value}>{children}</DaemonContext.Provider>
}

export function useDaemon() {
  const context = useContext(DaemonContext)
  if (!context) throw new Error('useDaemon must be used inside DaemonProvider')
  return context
}
