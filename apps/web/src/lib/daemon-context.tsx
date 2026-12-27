import { useQueryClient } from '@tanstack/react-query'
import {
  clearComposerPreferences,
  clearProviderProbeCache,
  DaemonLink,
  hostFileOwner,
  LauncherClient,
  LauncherConnectionError,
  providerSettingsChanged,
  type DaemonSettings,
} from '@launcher/client'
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
  daemonScopeKey,
  loadStoredConnection,
  readRememberedLogin,
  storeConnection,
  storeRememberedLogin,
  validateConnectionConfig,
  type ConnectionConfig,
} from './connection'
import { browserComposerPreferenceStorage } from './composer-preferences'
import { translate, useI18n } from './i18n'
import { clearImageCache } from './image-cache'
import { browserNavigationStorage, clearRememberedNavigation } from './navigation-memory'
import { browserProviderProbeStorage } from './provider-probe-cache'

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
  serverKey: string | null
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

function pageVisible(): boolean {
  return typeof document === 'undefined' || document.visibilityState !== 'hidden'
}

export function DaemonProvider({ children }: { children: ReactNode }) {
  const { locale } = useI18n()
  const localeRef = useRef(locale)
  useEffect(() => {
    localeRef.current = locale
  }, [locale])
  const queryClient = useQueryClient()
  const [client, setClient] = useState<LauncherClient | null>(null)
  const clientRef = useRef<LauncherClient | null>(null)
  const linkRef = useRef<DaemonLink | null>(null)
  const unsubscribeLinkRef = useRef<(() => void) | null>(null)
  const unsubscribeServiceRef = useRef<(() => void) | null>(null)
  const [config, setConfig] = useState<ConnectionConfig | null>(null)
  const configRef = useRef<ConnectionConfig | null>(null)
  useEffect(() => {
    configRef.current = config
  }, [config])
  const [phase, setPhase] = useState<ConnectionPhase>(() => {
    const hasBootstrap = bundledWebUI
      ? Boolean(readRememberedLogin())
      : Boolean(loadStoredConnection())
    return hasBootstrap ? 'booting' : 'disconnected'
  })
  const [hasConnectedOnce, setHasConnectedOnce] = useState(false)
  const hasConnectedOnceRef = useRef(false)
  useEffect(() => {
    hasConnectedOnceRef.current = hasConnectedOnce
  }, [hasConnectedOnce])
  const [connectionCount, setConnectionCount] = useState(0)
  const [error, setError] = useState<string | null>(null)
  const generation = useRef(0)
  const bootstrapped = useRef(false)

  const closeActiveLink = useCallback(() => {
    unsubscribeLinkRef.current?.()
    unsubscribeLinkRef.current = null
    unsubscribeServiceRef.current?.()
    unsubscribeServiceRef.current = null
    const existingLink = linkRef.current
    linkRef.current = null
    const existingClient = clientRef.current
    clientRef.current = null
    existingClient?.service.dispose()
    if (existingLink) existingLink.close()
    else existingClient?.disconnect()
    return existingClient
  }, [])

  const open = useCallback(
    async (candidate: ConnectionConfig, resume = false) => {
      const normalizedBase = bundledWebUI
        ? {
            address: window.location.origin.replace(/^http/, 'ws'),
            token: candidate.token,
            remember: candidate.remember,
            serverKey: candidate.serverKey,
          }
        : validateConnectionConfig(candidate, (key) => translate(localeRef.current, key))
      const previous = closeActiveLink()
      const previousKey = configRef.current ? daemonScopeKey(configRef.current) : null
      const reuseKey =
        normalizedBase.serverKey ??
        (configRef.current?.address === normalizedBase.address
          ? configRef.current.serverKey
          : undefined)
      const serverKey = reuseKey ?? crypto.randomUUID()
      const normalized: ConnectionConfig = { ...normalizedBase, serverKey }
      const attempt = ++generation.current

      if (previous) clearImageCache(hostFileOwner(previous))
      if (previousKey) {
        queryClient.removeQueries({ queryKey: ['daemon', previousKey] })
      }
      setPhase('connecting')
      setError(null)
      const visibleConfig = bundledWebUI ? { ...normalized, token: '' } : normalized
      configRef.current = visibleConfig
      setConfig(visibleConfig)

      const webLogin = bundledWebUI
        ? resume
          ? 'resume'
          : normalized.remember
            ? 'remember'
            : 'password'
        : undefined
      const pinKey = 'launcher.instance.' + normalized.address
      const storePinKey = 'launcher.store.' + normalized.address
      let storedInstance: string | undefined
      let storedStoreId: string | undefined
      try {
        const storage = normalized.remember ? window.localStorage : window.sessionStorage
        const fallback = normalized.remember ? window.sessionStorage : window.localStorage
        storedInstance = storage.getItem(pinKey) ?? fallback.getItem(pinKey) ?? undefined
        storedStoreId = storage.getItem(storePinKey) ?? fallback.getItem(storePinKey) ?? undefined
      } catch { /* A private browser can still connect with an in-memory pin. */ }

      const next = new LauncherClient({
        onDiagnostic: (event) => console.warn('Launcher', event),
        instanceId: storedInstance,
        storeId: storedStoreId,
        onRecoveredSession: (session) => {
          if (clientRef.current !== next) return
          const queryKey = ['daemon', serverKey, 'session', session.id]
          void queryClient.cancelQueries({ queryKey, exact: true }, { silent: true, revert: false })
          queryClient.setQueryData(queryKey, session)
        },
        onInstanceId: (id) => {
          try {
            const storage = normalized.remember ? window.localStorage : window.sessionStorage
            storage.setItem(pinKey, id)
          } catch { /* Keep the authenticated pin for this page. */ }
        },
        onStoreId: (id) => {
          try {
            const storage = normalized.remember ? window.localStorage : window.sessionStorage
            storage.setItem(storePinKey, id)
          } catch { /* Keep the authenticated store pin for this page. */ }
        },
        address: normalized.address,
        token: normalized.token,
        webLogin,
      })
      clientRef.current = next
      setClient(next)

      const attachLink = (alreadyConnected: boolean) => {
        const link = new DaemonLink({
          client: next,
          active: pageVisible() && !next.service.snapshot().paused,
        })
        linkRef.current = link
        let seenConnections = alreadyConnected ? 1 : 0
        unsubscribeLinkRef.current = link.subscribe((snapshot) => {
          if (generation.current !== attempt || linkRef.current !== link || snapshot.phase === 'closed') {
            return
          }
          if (snapshot.phase === 'connected') {
            if (snapshot.connections > seenConnections) {
              seenConnections = snapshot.connections
              if (!hasConnectedOnceRef.current) {
                try {
                  if (!bundledWebUI) storeConnection(normalized)
                  else if (normalized.remember && next.rememberedSession && next.rememberedSession !== readRememberedLogin()) {
                    storeRememberedLogin(next.rememberedSession)
                  }
                } catch { /* Initial store failure is handled on explicit connect. */ }
              }
              setHasConnectedOnce(true)
              setConnectionCount((count) => count + 1)
              setError(null)
              setPhase('connected')
              void queryClient.invalidateQueries({ queryKey: ['daemon', serverKey] })
            }
            return
          }
          if (next.service.snapshot().paused) {
            setPhase('connecting')
            return
          }
          if (snapshot.phase === 'reconnecting') {
            setError(snapshot.outage?.reason ?? translate(localeRef.current, 'web.daemon_connection_closed'))
            setPhase('error')
            return
          }
          if (snapshot.phase === 'error') {
            if (bundledWebUI && next.rememberedSession && readRememberedLogin() === next.rememberedSession) {
              clearRememberedLogin()
              setHasConnectedOnce(false)
            }
            setError(snapshot.error ?? translate(localeRef.current, 'web.daemon_connection_closed'))
            setPhase('error')
          }
        })
        unsubscribeServiceRef.current = next.service.subscribe(() => {
          if (generation.current !== attempt || linkRef.current !== link) return
          const active = pageVisible() && !next.service.snapshot().paused
          link.setActive(active)
          if (active && link.state.phase !== 'connected') {
            void link.retryNow()
          }
        })
        void link.open()
      }

      try {
        await next.connect()
        if (generation.current !== attempt) {
          next.disconnect()
          return
        }
        if (!bundledWebUI) {
          try {
            storeConnection(normalized)
          } catch {
            next.disconnect()
            throw new Error(translate(localeRef.current, 'web.remember_unavailable'))
          }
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
        setHasConnectedOnce(true)
        setConnectionCount((count) => count + 1)
        setPhase('connected')
        attachLink(true)
      } catch (cause) {
        if (generation.current !== attempt) return
        const rejected = cause instanceof LauncherConnectionError && cause.kind === 'rejected'
        const retryable = normalized.remember && cause instanceof LauncherConnectionError && cause.retryable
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
        if (retryable) {
          attachLink(false)
        }
        throw new Error(message, { cause })
      }
    },
    [closeActiveLink, queryClient],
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

  useEffect(() => {
    if (typeof document === 'undefined') return
    const onVisibility = () => {
      const link = linkRef.current
      const activeClient = clientRef.current
      if (!link || !activeClient) return
      link.setActive(pageVisible() && !activeClient.service.snapshot().paused)
    }
    document.addEventListener('visibilitychange', onVisibility)
    return () => document.removeEventListener('visibilitychange', onVisibility)
  }, [])

  const reconnect = useCallback(async () => {
    const active = clientRef.current
    const currentConfig = configRef.current
    if (!active || !currentConfig) {
      throw new Error(translate(localeRef.current, 'web.daemon_not_configured'))
    }
    if (active.service.snapshot().paused) return
    const key = daemonScopeKey(currentConfig)
    const attempt = generation.current
    setPhase('connecting')
    setError(null)
    try {
      await active.forceReconnect()
      if (generation.current !== attempt) return
      try {
        if (!hasConnectedOnceRef.current) {
          if (!bundledWebUI) storeConnection(currentConfig)
          else if (currentConfig.remember && active.rememberedSession && active.rememberedSession !== readRememberedLogin()) {
            storeRememberedLogin(active.rememberedSession)
          }
        }
      } catch {
        active.disconnect()
        throw new Error(translate(localeRef.current, 'web.remember_unavailable'))
      }
      setHasConnectedOnce(true)
      setConnectionCount((count) => count + 1)
      setPhase('connected')
      void queryClient.invalidateQueries({ queryKey: ['daemon', key] })
    } catch (cause) {
      if (generation.current !== attempt) return
      const rejected = cause instanceof LauncherConnectionError && cause.kind === 'rejected'
      if (bundledWebUI && rejected) {
        if (active.rememberedSession && readRememberedLogin() === active.rememberedSession) {
          clearRememberedLogin()
        }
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
  }, [queryClient])

  const activeServerKey = config ? daemonScopeKey(config) : null

  useEffect(() => {
    if (!client || phase !== 'connected' || !activeServerKey) return
    const unsubscribeTaskState = client.subscribeTaskState((_revision, sessionIds) => {
      void queryClient.invalidateQueries({
        queryKey: ['daemon', activeServerKey, 'task-state'],
      })
      if (_revision === 0 && sessionIds?.length) return
      if (sessionIds && sessionIds.length > 0) {
        for (const sid of sessionIds) {
          void queryClient.invalidateQueries({
            queryKey: ['daemon', activeServerKey, 'session', sid],
          })
        }
      } else {
        void queryClient.invalidateQueries({
          queryKey: ['daemon', activeServerKey, 'session'],
        })
      }
    })
    const unsubscribeSettings = client.subscribeSettingsChanges(() => {
      const key = ['daemon', activeServerKey, 'settings']
      const before = queryClient.getQueryData<DaemonSettings>(key)
      void queryClient.invalidateQueries({ queryKey: key }).then(() => {
        if (!providerSettingsChanged(before, queryClient.getQueryData<DaemonSettings>(key))) return
        for (const name of ['providers', 'quota-history', 'plan-usage']) {
          void queryClient.invalidateQueries({ queryKey: ['daemon', activeServerKey, name] })
        }
      })
    })
    const unsubscribeProviderConfig = client.subscribeProviderConfigChanges((provider) => {
      void queryClient.invalidateQueries({
        queryKey: ['daemon', activeServerKey, 'providers'],
      })
      void queryClient.invalidateQueries({
        queryKey: ['daemon', activeServerKey, 'providers', 'inspect', provider],
      })
      void queryClient.invalidateQueries({
        queryKey: ['daemon', activeServerKey, 'composer-sources'],
      })
    })
    const unsubscribeComposerDrafts = client.subscribeComposerDraftChanges(() => {
      void queryClient.invalidateQueries({
        queryKey: ['daemon', activeServerKey, 'composer-drafts'],
      })
    })
    const unsubscribeQuota = client.subscribeQuotaUpdates((provider) => {
      void queryClient.invalidateQueries({
        queryKey: ['daemon', activeServerKey, 'plan-usage', provider],
      })
      void queryClient.invalidateQueries({
        queryKey: ['daemon', activeServerKey, 'quota-history'],
      })
    })
    return () => {
      unsubscribeTaskState()
      unsubscribeSettings()
      unsubscribeProviderConfig()
      unsubscribeComposerDrafts()
      unsubscribeQuota()
    }
  }, [activeServerKey, client, phase, queryClient])

  const disconnect = useCallback(() => {
    ++generation.current
    const existing = closeActiveLink()
    const key = configRef.current ? daemonScopeKey(configRef.current) : null
    setClient(null)
    if (bundledWebUI) {
      clearRememberedLogin()
      configRef.current = null
      setConfig(null)
    }
    if (existing) clearImageCache(hostFileOwner(existing))
    setHasConnectedOnce(false)
    setPhase('disconnected')
    setError(null)
    if (key) {
      queryClient.removeQueries({ queryKey: ['daemon', key] })
    }
  }, [closeActiveLink, queryClient])

  const forget = useCallback(() => {
    const currentConfig = configRef.current
    if (currentConfig) {
      const key = daemonScopeKey(currentConfig)
      clearProviderProbeCache(browserProviderProbeStorage(), key)
      clearComposerPreferences(browserComposerPreferenceStorage(), key)
      clearRememberedNavigation(browserNavigationStorage(), key)
      try {
        window.localStorage.removeItem('launcher.instance.' + currentConfig.address)
        window.sessionStorage.removeItem('launcher.instance.' + currentConfig.address)
        window.localStorage.removeItem('launcher.store.' + currentConfig.address)
        window.sessionStorage.removeItem('launcher.store.' + currentConfig.address)
      } catch { /* This browser only used an in-memory pin. */ }
    }
    disconnect()
    clearStoredConnection()
    configRef.current = null
    setClient(null)
    setConfig(null)
  }, [disconnect])

  useEffect(
    () => () => {
      closeActiveLink()
    },
    [closeActiveLink],
  )

  const value = useMemo<DaemonContextValue>(
    () => ({
      client,
      config,
      serverKey: activeServerKey,
      phase,
      hasConnectedOnce,
      connectionCount,
      error,
      connect: (next) => open(next, false),
      reconnect,
      disconnect,
      forget,
    }),
    [activeServerKey, client, config, connectionCount, disconnect, error, forget, hasConnectedOnce, open, phase, reconnect],
  )

  return <DaemonContext.Provider value={value}>{children}</DaemonContext.Provider>
}

export function useDaemon(): DaemonContextValue {
  const value = useContext(DaemonContext)
  if (!value) {
    throw new Error('useDaemon must be used within a DaemonProvider')
  }
  return value
}
