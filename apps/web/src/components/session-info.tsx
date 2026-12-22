import * as stylex from '@stylexjs/stylex'
import type { AgentSession } from '@launcher/client'
import { useCopyFeedback } from '@/hooks/use-copy-feedback'
import { providerCursorId } from '@/lib/daemon-api'
import { useI18n } from '@/lib/i18n'
import { colors, fonts } from '@/styles/tokens.stylex'
import { FloatingPopover, IconButton } from './primitives'

const styles = stylex.create({
  popover: {
    width: 'min(320px, calc(100vw - 16px))',
    padding: 12,
    display: 'flex',
    flexDirection: 'column',
    gap: 12,
    overflowY: 'auto',
  },
  label: {
    fontSize: fonts.subhead,
    color: colors.textSecondary,
  },
  row: {
    display: 'flex',
    alignItems: 'center',
    gap: 8,
  },
  value: {
    flex: 1,
    minWidth: 0,
    fontFamily: fonts.mono,
    fontSize: fonts.caption,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
    userSelect: 'text',
  },
})

function Identifier({ label, value }: { label: string; value: string }) {
  const { t } = useI18n()
  const { copied, copyText } = useCopyFeedback()
  const copyLabel = copied ? t('common.copied') : t('common.copy_named', { name: label })
  return (
    <div>
      <div {...stylex.props(styles.label)}>{label}</div>
      <div {...stylex.props(styles.row)}>
        <span {...stylex.props(styles.value)} title={value}>{value}</span>
        <IconButton
          icon={copied ? 'check' : 'copy'}
          size="sm"
          aria-label={copyLabel}
          title={copyLabel}
          onClick={() => void copyText(value)}
        />
      </div>
    </div>
  )
}

export function SessionInfo({ session }: { session: Pick<AgentSession, 'id' | 'provider_cursor'> }) {
  const { t } = useI18n()
  const threadId = session.provider_cursor && providerCursorId(session.provider_cursor)
  const title = t('environment.session_info')
  return (
    <FloatingPopover
      align="end"
      xstyle={styles.popover}
      trigger={<IconButton icon="info" title={title} aria-label={title} />}
    >
      <Identifier label={t('environment.task_id')} value={session.id} />
      {threadId?.trim() ? (
        <Identifier key={threadId} label={t('environment.agent_cli_thread_id')} value={threadId} />
      ) : null}
    </FloatingPopover>
  )
}
