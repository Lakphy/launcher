import * as stylex from '@stylexjs/stylex'
import appIconUrl from '../../../../resources/app-icon.png'
import { useI18n } from '@/lib/i18n'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { LauncherIcon } from './launcher-icon'
import { Button } from './primitives'

const styles = stylex.create({
  shell: {
    width: '100%',
    height: '100%',
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'center',
    backgroundColor: colors.sidebar,
    color: colors.text,
    padding: 24,
  },
  card: {
    display: 'flex',
    flexDirection: 'column',
    alignItems: 'center',
    gap: 14,
    maxWidth: 360,
    textAlign: 'center',
  },
  icon: {
    width: 44,
    height: 44,
    borderRadius: radii.md,
    userSelect: 'none',
  },
  statusRow: {
    display: 'flex',
    alignItems: 'center',
    gap: 8,
    fontSize: fonts.body,
    lineHeight: fonts.bodyLine,
    color: colors.textSecondary,
  },
  errorText: {
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    color: colors.danger,
  },
})

export function StartupScreen({
  message,
  error,
  onRetry,
}: {
  message?: string
  error?: string | null
  onRetry?: () => void
}) {
  const { t } = useI18n()
  return (
    <main {...stylex.props(styles.shell)}>
      <div {...stylex.props(styles.card)}>
        <img src={appIconUrl} alt="Launcher" {...stylex.props(styles.icon)} />
        {error ? (
          <>
            <p {...stylex.props(styles.errorText)}>{error}</p>
            {onRetry ? (
              <Button variant="secondary" onClick={onRetry}>
                {t('actions.retry')}
              </Button>
            ) : null}
          </>
        ) : (
          <div {...stylex.props(styles.statusRow)}>
            <LauncherIcon name="loaderCircle" size="sm" spin />
            <span>{message ?? t('web.connecting')}</span>
          </div>
        )}
      </div>
    </main>
  )
}
