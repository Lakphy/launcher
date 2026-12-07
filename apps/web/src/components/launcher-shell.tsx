import * as stylex from '@stylexjs/stylex'
import { lazy, Suspense, useEffect } from 'react'
import { useDaemon } from '@/lib/daemon-context'
import { useI18n } from '@/lib/i18n'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { ConnectionPanel } from './connection-panel'
import { Button } from './primitives/button'
import { LauncherIcon } from './launcher-icon'
import { StartupScreen } from './startup-screen'

const loadLauncherApp = () => import('./launcher-app')
const LauncherApp = lazy(() => loadLauncherApp().then((mod) => ({ default: mod.LauncherApp })))

const styles = stylex.create({
  shellHost: {
    position: 'relative',
    width: '100%',
    height: '100%',
  },
  reconnectBanner: {
    position: 'fixed',
    top: 44,
    left: '50%',
    transform: 'translateX(-50%)',
    zIndex: 100,
    display: 'flex',
    alignItems: 'center',
    gap: 10,
    paddingTop: 7,
    paddingBottom: 7,
    paddingLeft: 12,
    paddingRight: 10,
    borderRadius: radii.lg,
    backgroundColor: colors.surface,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.warning,
    boxShadow: '0 8px 24px rgba(0, 0, 0, 0.24)',
    color: colors.text,
    fontSize: fonts.subhead,
    maxWidth: 'min(520px, calc(100vw - 24px))',
  },
  bannerText: {
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  bannerIcon: {
    color: colors.warning,
    display: 'inline-flex',
    flexShrink: 0,
  },
})

export function LauncherShell() {
  const { phase, hasConnectedOnce, error, reconnect, disconnect } = useDaemon()
  const { t } = useI18n()

  useEffect(() => {
    if (phase === 'connecting' || phase === 'connected') {
      void loadLauncherApp()
    }
  }, [phase])

  if (phase === 'booting') {
    return <StartupScreen />
  }

  if (!hasConnectedOnce && phase !== 'connected') {
    return <ConnectionPanel />
  }

  const reconnecting = phase === 'connecting'
  const disconnectedError = phase === 'error' || phase === 'disconnected'

  return (
    <div {...stylex.props(styles.shellHost)}>
      <Suspense fallback={<StartupScreen />}>
        <LauncherApp />
      </Suspense>
      {(reconnecting || disconnectedError) && (
        <div role="status" aria-live="polite" {...stylex.props(styles.reconnectBanner)}>
          <span {...stylex.props(styles.bannerIcon)}>
            <LauncherIcon
              name={reconnecting ? 'loaderCircle' : 'alert'}
              size="sm"
              spin={reconnecting}
            />
          </span>
          <span {...stylex.props(styles.bannerText)}>
            {reconnecting
              ? t('daemon.phase_connecting')
              : (error ?? t('web.daemon_connection_closed'))}
          </span>
          {!reconnecting && (
            <>
              <Button size="sm" variant="primary" onClick={() => void reconnect().catch(() => {})}>
                {t('provider_page.retry')}
              </Button>
              <Button size="sm" variant="ghost" onClick={disconnect}>
                {t('daemon.disconnect')}
              </Button>
            </>
          )}
        </div>
      )}
    </div>
  )
}
