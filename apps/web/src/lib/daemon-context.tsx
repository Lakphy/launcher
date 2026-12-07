import { useQueryClient } from '@tanstack/react-query'
import { LauncherClient, LauncherConnectionError } from '@launcher/client'
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from 'react'
import {
  clearRememberedLogin,
  clearStoredConnection,
  loadStoredConnection,
  readRememberedLogin,
  storeConnection,
  storeRememberedLogin,
  validateConnectionConfig,
  type ConnectionConfig,
} from './connection'
import { translate, useI18n } from './i18n'
import { clearImageCache } from './image-cache'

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
  hasConnectedOnce: boolean
  connectionCount: number
  error: string | null
  connect: (config: ConnectionConfig) => Promise<void>
  reconnect: () => Promise<void>
  disconnect: () => void
  forget: () => void
}

const DaemonContext = createContext<DaemonContextValue | null>(null)

const MAX_AUTO_RECONNECT_ATTEMPTS = 6

export function DaemonProvider({ children }: { children: ReactNode }) {
  const { locale } = useI18n()
  const localeRef = useRef(locale)
  useEffect(() => {
    localeRef.current = locale
  }, [locale])
  const queryClient = useQueryClient()
  const [client, setClient] = useState<LauncherClient | null>(null)
  const clientRef = useRef<LauncherClient | null>(null)
  const [config, setConfig] = useState<ConnectionConfig | null>(null)
  const [phase, setPhase] = useState<ConnectionPhase>(() => {
    const hasBootstrap = bundledWebUI
      ? Boolean(readRememberedLogin())
      : Boolean(loadStoredConnection())
    return hasBootstrap ? 'booting' : 'disconnected'
  })
  const [hasConnectedOnce, setHasConnectedOnce] = useState(false)
  const [connectionCount, setConnectionCount] = useState(0)
  const [error, setError] = useState<string | null>(null)
  const generation = useRef(0)
  const bootstrapped = useRef(false)
  const manualDisconnectRef = useRef(false)
  const autoReconnectAttemptsRef = useRef(0)
  const autoReconnectTimerRef = useRef<number | null>(null)
  const syncedLocaleRef = useRef<string | null>(null)

  const clearAutoReconnect = useCallback(() => {
    if (autoReconnectTimerRef.current !== null) {
      window.clearTimeout(autoReconnectTimerRef.current)
      autoReconnectTimerRef.current = null
    }
  }, [])

  const open = useCallback(
    async (candidate: ConnectionConfig, resume = false) => {
      clearAutoReconnect()
      manualDisconnectRef.current = false
      autoReconnectAttemptsRef.current = 0
      const normalized = bundledWebUI
        ? {
            address: window.location.origin.replace(/^http/, 'ws'),
            token: candidate.token,
            remember: candidate.remember,
          }
        : validateConnectionConfig(candidate, (key) => translate(localeRef.current, key))
      const attempt = ++generation.current
      clientRef.current?.disconnect()
      clearImageCache()
      queryClient.clear()
      setPhase('connecting')
      setError(null)
      setConfig(bundledWebUI ? { ...normalized, token: '' } : normalized)

      const webLogin = bundledWebUI
        ? resume
          ? 'resume'
          : normalized.remember
            ? 'remember'
            : 'password'
        : undefined
      const next = new LauncherClient({
        address: normalized.address,
        token: normalized.token,
        webLogin,
      })
      clientRef.current = next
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
            throw new Error(translate(localeRef.current, 'web.remember_unavailable'))
          }
        } else if (webLogin === 'password') {
          clearRememberedLogin()
        }
        syncedLocaleRef.current = null
        setHasConnectedOnce(true)
        setConnectionCount((count) => count + 1)
        setPhase('connected')
      } catch (cause) {
        if (generation.current !== attempt) return
        const rejected = cause instanceof LauncherConnectionError && cause.kind === 'rejected'
        if (resume && rejected && readRememberedLogin() === normalized.token) {
          clearRememberedLogin()
        }
        const message =
          bundledWebUI && rejected
            ? translate(
                localeRef.current,
                resume ? 'web.remember_expired' : 'daemon.web_login_failed',
              )
            : cause instanceof Error
              ? cause.message
              : String(cause)
        setHasConnectedOnce(false)
        setError(message)
        setPhase('error')
        throw new Error(message, { cause })
      }
    },
    [clearAutoReconnect, queryClient],
  )

  useEffect(() => {
    if (bootstrapped.current) return
    bootstrapped.current = true
    const remembered = bundledWebUI ? readRememberedLogin() : null
    const stored = !bundledWebUI ? loadStoredConnection() : null
    if (!remembered && !stored) return
    queueMicrotask(() => {
      if (remembered) {
        void open({ address: '', token: remembered, remember: true }, true).catch(() => {})
      } else if (stored) {
        void open(stored).catch(() => {})
      }
    })
  }, [open])

  const reconnect = useCallback(async () => {
    clearAutoReconnect()
    const active = clientRef.current
    if (!active || !config) {
      throw new Error(translate(localeRef.current, 'web.daemon_not_configured'))
    }
    const attempt = ++generation.current
    manualDisconnectRef.current = false
    setPhase('connecting')
    setError(null)
    try {
      await active.forceReconnect()
      if (generation.current !== attempt) return
      autoReconnectAttemptsRef.current = 0
      syncedLocaleRef.current = null
      setHasConnectedOnce(true)
      setConnectionCount((count) => count + 1)
      setPhase('connected')
      void queryClient.invalidateQueries()
    } catch (cause) {
      if (generation.current !== attempt) return
      const rejected = cause instanceof LauncherConnectionError && cause.kind === 'rejected'
      if (bundledWebUI && rejected) {
        clearRememberedLogin()
        setHasConnectedOnce(false)
      }
      const message =
        bundledWebUI && rejected
          ? translate(localeRef.current, 'web.remember_expired')
          : cause instanceof Error
            ? cause.message
            : String(cause)
      setError(message)
      setPhase('error')
      throw cause
    }
  }, [clearAutoReconnect, config, queryClient])

  useEffect(() => {
    if (!client || phase !== 'connected') return
    if (syncedLocaleRef.current === locale) return
    syncedLocaleRef.current = locale
    void client
      .request({ type: 'setLocale', language: locale })
      .then(() => {
        if (!config) return
        void queryClient.invalidateQueries({
          queryKey: ['daemon', config.address, 'providers'],
        })
        void queryClient.invalidateQueries({
          queryKey: ['daemon', config.address, 'composer-sources'],
        })
      })
      .catch(() => {
        // Older daemons may not implement setLocale.
      })
  }, [client, config, locale, phase, queryClient])

  useEffect(() => {
    if (!client || phase !== 'connected') return
    const unsubscribeTaskState = client.subscribeTaskState((_revision, sessionIds) => {
      if (!config) return
      void queryClient.invalidateQueries({
        queryKey: ['daemon', config.address, 'task-state'],
      })
      if (sessionIds && sessionIds.length > 0) {
        for (const sid of sessionIds) {
          void queryClient.invalidateQueries({
            queryKey: ['daemon', config.address, 'session', sid],
          })
        }
      } else {
        void queryClient.invalidateQueries({
          queryKey: ['daemon', config.address, 'session'],
        })
      }
    })
    const unsubscribeSettings = client.subscribeSettingsChanges(() => {
      if (!config) return
      void queryClient.invalidateQueries({
        queryKey: ['daemon', config.address, 'settings'],
      })
      void queryClient.invalidateQueries({
        queryKey: ['daemon', config.address, 'providers'],
      })
      void queryClient.invalidateQueries({
        queryKey: ['daemon', config.address, 'quota-history'],
      })
      void queryClient.invalidateQueries({
        queryKey: ['daemon', config.address, 'plan-usage'],
      })
    })
    const unsubscribeProviderConfig = client.subscribeProviderConfigChanges((provider) => {
      if (!config) return
      void queryClient.invalidateQueries({
        queryKey: ['daemon', config.address, 'providers'],
      })
      void queryClient.invalidateQueries({
        queryKey: ['daemon', config.address, 'providers', 'inspect', provider],
      })
      void queryClient.invalidateQueries({
        queryKey: ['daemon', config.address, 'composer-sources'],
      })
    })
    const unsubscribeComposerDrafts = client.subscribeComposerDraftChanges(() => {
      if (!config) return
      void queryClient.invalidateQueries({
        queryKey: ['daemon', config.address, 'composer-drafts'],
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
    const unsubscribeConnection = client.subscribeConnectionState((state) => {
      if (state === 'disconnected' && !manualDisconnectRef.current) {
        setError(translate(localeRef.current, 'web.daemon_connection_closed'))
        setPhase('error')
        const attempt = autoReconnectAttemptsRef.current
        if (attempt < MAX_AUTO_RECONNECT_ATTEMPTS) {
          autoReconnectAttemptsRef.current = attempt + 1
          const delayMs = Math.min(8_000, 1_000 * 2 ** attempt)
          clearAutoReconnect()
          autoReconnectTimerRef.current = window.setTimeout(() => {
            autoReconnectTimerRef.current = null
            if (!manualDisconnectRef.current && clientRef.current === client) {
              void reconnect().catch(() => {})
            }
          }, delayMs)
        }
      }
    })
    return () => {
      unsubscribeTaskState()
      unsubscribeSettings()
      unsubscribeProviderConfig()
      unsubscribeComposerDrafts()
      unsubscribeQuota()
      unsubscribeConnection()
    }
  }, [clearAutoReconnect, client, config, phase, queryClient, reconnect])

  const disconnect = useCallback(() => {
    clearAutoReconnect()
    manualDisconnectRef.current = true
    ++generation.current
    const existing = clientRef.current
    if (bundledWebUI) {
      clearRememberedLogin()
      clientRef.current = null
      setClient(null)
      setConfig(null)
    }
    existing?.disconnect()
    clearImageCache()
    setHasConnectedOnce(false)
    setPhase('disconnected')
    setError(null)
    queryClient.clear()
  }, [clearAutoReconnect, queryClient])

  const forget = useCallback(() => {
    disconnect()
    clearStoredConnection()
    clientRef.current = null
    setClient(null)
    setConfig(null)
  }, [disconnect])

  useEffect(
    () => () => {
      clearAutoReconnect()
      clientRef.current?.disconnect()
    },
    [clearAutoReconnect],
  )

  const value = useMemo<DaemonContextValue>(
    () => ({
      client,
      config,
      phase,
      hasConnectedOnce,
      connectionCount,
      error,
      connect: open,
      reconnect,
      disconnect,
      forget,
    }),
    [
      client,
      config,
      phase,
      hasConnectedOnce,
      connectionCount,
      error,
      open,
      reconnect,
      disconnect,
      forget,
    ],
  )

  return <DaemonContext.Provider value={value}>{children}</DaemonContext.Provider>
}

export function useDaemon(): DaemonContextValue {
  const ctx = useContext(DaemonContext)
  if (!ctx) {
    throw new Error('useDaemon must be used within a DaemonProvider')
  }
  return ctx
}
