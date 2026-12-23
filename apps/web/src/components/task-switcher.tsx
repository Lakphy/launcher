import * as stylex from '@stylexjs/stylex'
import type { AgentSession, Project } from '@launcher/client'
import { displayTitle } from '@/lib/daemon-api'
import { useI18n } from '@/lib/i18n'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { LauncherIcon, ProviderIcon } from './launcher-icon'

const fadeIn = stylex.keyframes({
  '0%': { opacity: 0 },
  '100%': { opacity: 1 },
})

const scaleIn = stylex.keyframes({
  '0%': { opacity: 0, transform: 'scale(0.96) translateY(6px)' },
  '100%': { opacity: 1, transform: 'scale(1) translateY(0)' },
})

const styles = stylex.create({
  overlay: {
    position: 'fixed',
    inset: 0,
    zIndex: 90,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'center',
    backgroundColor: colors.scrimModal,
    padding: 24,
    animationName: fadeIn,
    animationDuration: '140ms',
    animationTimingFunction: 'cubic-bezier(0.22, 1, 0.36, 1)',
    animationFillMode: 'both',
  },
  panel: {
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: colors.raised,
    padding: 14,
    display: 'grid',
    gridTemplateColumns: 'repeat(auto-fit, minmax(176px, 194px))',
    gap: 10,
    maxWidth: 1024,
    animationName: scaleIn,
    animationDuration: '170ms',
    animationTimingFunction: 'cubic-bezier(0.22, 1, 0.36, 1)',
    animationFillMode: 'both',
  },
  card: {
    width: 194,
    height: 152,
    padding: 10,
    borderRadius: radii.md,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: {
      default: colors.border,
      ':hover': colors.borderStrong,
    },
    backgroundColor: {
      default: colors.surface,
      ':hover': colors.overlay,
    },
    display: 'flex',
    flexDirection: 'column',
    gap: 8,
    cursor: 'pointer',
    textAlign: 'left',
    transitionProperty: 'background-color, border-color, transform',
    transitionDuration: '130ms',
    transitionTimingFunction: 'cubic-bezier(0.22, 1, 0.36, 1)',
    transform: {
      default: 'scale(1)',
      ':active': 'scale(0.98)',
    },
  },
  cardSelected: {
    borderColor: colors.accent,
    backgroundColor: colors.overlayStrong,
  },
  preview: {
    flex: 1,
    borderRadius: radii.sm,
    backgroundColor: colors.inset,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    padding: 8,
    overflow: 'hidden',
    fontSize: fonts.caption,
    lineHeight: fonts.captionLine,
    color: colors.textTertiary,
  },
  meta: {
    display: 'flex',
    alignItems: 'center',
    gap: 6,
    minWidth: 0,
  },
  title: {
    flex: 1,
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
    fontSize: fonts.subhead,
    fontWeight: 500,
    color: colors.text,
  },
})

export function TaskSwitcher({
  open,
  sessions,
  projects,
  selectedIndex,
  onPick,
  onClose,
}: {
  open: boolean
  sessions: AgentSession[]
  projects: Project[]
  selectedIndex: number
  onPick: (sessionId: string) => void
  onClose: () => void
}) {
  const { t } = useI18n()
  if (!open || sessions.length === 0) return null
  const projectMap = new Map(projects.map((p) => [p.id, p.name]))
  const visible = sessions.slice(0, 10)

  return (
    <div {...stylex.props(styles.overlay)} onClick={onClose} role="dialog" aria-label={t('session.switcher')}>
      <div {...stylex.props(styles.panel)} onClick={(e) => e.stopPropagation()}>
        {visible.map((session, idx) => {
          const active = idx === selectedIndex
          const previewText =
            session.messages.at(-1)?.content.slice(0, 140) ||
            projectMap.get(session.project_id) ||
            session.provider
          return (
            <button
              key={session.id}
              type="button"
              onClick={() => onPick(session.id)}
              {...stylex.props(styles.card, active && styles.cardSelected)}
            >
              <div {...stylex.props(styles.preview)}>{previewText}</div>
              <div {...stylex.props(styles.meta)}>
                <ProviderIcon provider={session.provider} size="xs" />
                <span {...stylex.props(styles.title)}>{displayTitle(session, t('session.new_task'))}</span>
                {session.status === 'working' ? (
                  <LauncherIcon name="loaderCircle" size="xs" spin />
                ) : null}
              </div>
            </button>
          )
        })}
      </div>
    </div>
  )
}
