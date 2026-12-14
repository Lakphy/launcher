import * as stylex from '@stylexjs/stylex'
import { lazy, Suspense, useState, type FormEvent } from 'react'
import appIconUrl from '../../../../resources/app-icon.png'
import { useDaemon, bundledWebUI } from '@/lib/daemon-context'
import { useI18n } from '@/lib/i18n'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { LauncherIcon } from './launcher-icon'
import { Button, CheckBox, IconButton, TextField } from './primitives'

const OfflineServicePanel = lazy(() =>
  import('./settings-view').then(({ ServicePanel }) => ({ default: ServicePanel })),
)

const cardEnter = stylex.keyframes({
  '0%': { opacity: 0, transform: 'scale(0.97) translateY(6px)' },
  '100%': { opacity: 1, transform: 'scale(1) translateY(0)' },
})

const styles = stylex.create({
  shell: {
    width: '100%',
    height: '100%',
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'center',
    padding: 20,
    backgroundColor: colors.sidebar,
    color: colors.text,
    overflowY: 'auto',
  },
  card: {
    width: 'min(400px, 100%)',
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: colors.raised,
    padding: 24,
    display: 'flex',
    flexDirection: 'column',
    gap: 18,
    animationName: cardEnter,
    animationDuration: '200ms',
    animationTimingFunction: 'cubic-bezier(0.22, 1, 0.36, 1)',
    animationFillMode: 'both',
  },
  header: {
    display: 'flex',
    flexDirection: 'column',
    alignItems: 'center',
    gap: 10,
    textAlign: 'center',
  },
  appIcon: {
    width: 44,
    height: 44,
    borderRadius: radii.md,
  },
  title: {
    margin: 0,
    fontSize: fonts.title,
    lineHeight: fonts.titleLine,
    fontWeight: 600,
    color: colors.text,
  },
  subtitle: {
    margin: 0,
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    color: colors.textTertiary,
  },
  form: {
    display: 'flex',
    flexDirection: 'column',
    gap: 12,
  },
  field: {
    display: 'flex',
    flexDirection: 'column',
    gap: 6,
  },
  label: {
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    fontWeight: 500,
    color: colors.textSecondary,
  },
  rememberRow: {
    display: 'flex',
    alignItems: 'center',
    gap: 8,
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    color: colors.textSecondary,
    cursor: 'pointer',
    userSelect: 'none',
  },
  errorBox: {
    display: 'flex',
    alignItems: 'flex-start',
    gap: 8,
    paddingBlock: 8,
    paddingInline: 10,
    borderRadius: radii.sm,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: colors.dangerSoft,
    color: colors.danger,
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
  },
  note: {
    margin: 0,
    fontSize: fonts.caption,
    lineHeight: fonts.captionLine,
    color: colors.textTertiary,
    textAlign: 'center',
  },
  submit: {
    width: '100%',
    marginTop: 2,
  },
})

export function ConnectionPanel() {
  const { config, phase, error, connect, client, forget } = useDaemon()
  const { t } = useI18n()
  const [address, setAddress] = useState(config?.address ?? 'ws://127.0.0.1:34123')
  const [token, setToken] = useState(bundledWebUI ? '' : (config?.token ?? ''))
  const [remember, setRemember] = useState(config?.remember ?? true)
  const [showSecret, setShowSecret] = useState(false)
  const [localError, setLocalError] = useState<string | null>(null)

  const [showService, setShowService] = useState(false)
  const [edited, setEdited] = useState(false)
  const connecting = phase === 'connecting'
  const activeError = localError ?? error

  async function handleSubmit(event: FormEvent) {
    event.preventDefault()
    setLocalError(null)
    setEdited(false)
    setShowService(false)
    try {
      await connect({
        address: bundledWebUI ? '' : address.trim(),
        token,
        remember,
      })
    } catch (cause) {
      setLocalError(cause instanceof Error ? cause.message : String(cause))
    }
  }

  return (
    <main {...stylex.props(styles.shell)}>
      <section
        {...stylex.props(styles.card)}
        aria-label={bundledWebUI ? t('web.bundled_title') : t('web.connect_title')}
      >
        <header {...stylex.props(styles.header)}>
          <img src={appIconUrl} alt="Launcher" {...stylex.props(styles.appIcon)} />
          <h1 {...stylex.props(styles.title)}>
            {bundledWebUI ? t('web.bundled_title') : t('web.connect_title')}
          </h1>
          <p {...stylex.props(styles.subtitle)}>
            {bundledWebUI ? t('web.bundled_subtitle') : t('web.connect_subtitle')}
          </p>
        </header>

        <form onSubmit={(e) => void handleSubmit(e)} {...stylex.props(styles.form)}>
          {!bundledWebUI ? (
            <label {...stylex.props(styles.field)}>
              <span {...stylex.props(styles.label)}>{t('web.daemon_url')}</span>
              <TextField
                size="lg"
                mono
                leadingIcon="server"
                value={address}
                onChange={(e) => {
                  if (config?.token === token) setToken('')
                  setEdited(true)
                  setAddress(e.target.value)
                }}
                placeholder="wss://daemon.example.com"
                autoComplete="url"
                disabled={connecting}
                required
              />
            </label>
          ) : null}

          <label {...stylex.props(styles.field)}>
            <span {...stylex.props(styles.label)}>
              {bundledWebUI ? t('web.password_label') : t('web.token_label')}
            </span>
            <TextField
              size="lg"
              mono={!bundledWebUI}
              leadingIcon="lock"
              type={showSecret ? 'text' : 'password'}
              value={token}
              onChange={(e) => {
                setEdited(true)
                setToken(e.target.value)
              }}
              placeholder={
                bundledWebUI ? t('web.password_placeholder') : t('web.token_placeholder')
              }
              autoComplete={bundledWebUI ? 'current-password' : 'off'}
              autoFocus
              disabled={connecting}
              required
              trailing={
                <IconButton
                  icon={showSecret ? 'eyeOff' : 'eye'}
                  size="sm"
                  aria-label={showSecret ? t('actions.hide') : t('actions.show')}
                  onClick={() => setShowSecret((prev) => !prev)}
                />
              }
            />
          </label>

          <label {...stylex.props(styles.rememberRow)}>
            <CheckBox
              checked={remember}
              onCheckedChange={setRemember}
              disabled={connecting}
              aria-label={bundledWebUI ? t('web.remember_me') : t('web.remember_connection')}
            />
            <span>
              {bundledWebUI ? t('web.remember_30_days') : t('web.remember_connection')}
            </span>
          </label>

          {activeError ? (
            <div role="alert" {...stylex.props(styles.errorBox)}>
              <LauncherIcon name="alert" size="sm" />
              <span>{activeError}</span>
            </div>
          ) : null}

          <Button
            type="submit"
            variant="primary"
            size="lg"
            disabled={connecting || !token.trim() || (!bundledWebUI && !address.trim())}
            xstyle={styles.submit}
          >
            {connecting ? <LauncherIcon name="loaderCircle" size="sm" spin /> : null}
            <span>{connecting ? t('web.connecting') : t('web.connect_action')}</span>
          </Button>
        </form>

        {client && !edited && phase === 'error' && (
          <>
            {showService ? (
              <Suspense fallback={null}>
                <OfflineServicePanel service={client.service} />
              </Suspense>
            ) : (
              <Button variant="secondary" size="sm" onClick={() => setShowService(true)}>
                {t('daemon.service_refresh')}
              </Button>
            )}
            <Button variant="secondary" size="sm" onClick={() => {
              forget()
              setToken('')
              setLocalError(null)
            }}>
              {t('actions.disconnect')}
            </Button>
          </>
        )}

        <p {...stylex.props(styles.note)}>
          {bundledWebUI ? t('web.bundled_notice') : t('web.remote_notice')}
        </p>
      </section>
    </main>
  )
}
