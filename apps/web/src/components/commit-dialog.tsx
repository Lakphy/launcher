import * as stylex from '@stylexjs/stylex'
import type { AgentInvocation, CommitSnapshot } from '@launcher/client'
import { toast } from '@ui-sdk/react/toast'
import { useEffect, useState } from 'react'
import {
  commitWorkspace,
  generateWorkspaceCommitMessage,
  inspectWorkspaceCommit,
  pushWorkspace,
} from '@/lib/daemon-api'
import { useDaemon } from '@/lib/daemon-context'
import { useI18n } from '@/lib/i18n'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { LauncherIcon } from './launcher-icon'
import { Button, CheckBox, IconButton, ModalDialog, ModalTitle, TextArea } from './primitives'

const styles = stylex.create({
  header: {
    height: 44,
    paddingInline: 16,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 8,
  },
  branchRow: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 8,
    minWidth: 0,
  },
  body: {
    padding: 16,
    display: 'flex',
    flexDirection: 'column',
    gap: 12,
  },
  optionRow: {
    height: 44,
    paddingInline: 12,
    borderRadius: radii.md,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.surface,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 8,
    cursor: 'pointer',
    transitionProperty: 'background-color, border-color',
    transitionDuration: '120ms',
  },
  optionLeft: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 8,
    fontSize: fonts.body,
    color: colors.text,
  },
  stats: {
    display: 'inline-flex',
    gap: 6,
    fontFamily: fonts.mono,
    fontSize: fonts.caption,
  },
  actions: {
    display: 'flex',
    flexDirection: 'column',
    gap: 6,
  },
  actionBtn: {
    width: '100%',
    height: 36,
    justifyContent: 'space-between',
    paddingInline: 12,
  },
  hint: {
    fontSize: fonts.caption,
    color: colors.textTertiary,
  },
})

export function CommitDialog({
  open,
  onOpenChange,
  cwd,
  invocation,
  onCompleted,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  cwd: string | null
  invocation: AgentInvocation | null
  onCompleted: () => void
}) {
  const { t } = useI18n()
  const { client } = useDaemon()
  const [snapshot, setSnapshot] = useState<CommitSnapshot | null>(null)
  const [message, setMessage] = useState('')
  const [includeUnstaged, setIncludeUnstaged] = useState(true)
  const [busy, setBusy] = useState<'commit' | 'commitPush' | 'push' | null>(null)

  useEffect(() => {
    if (!open || !client || !cwd) return
    let cancelled = false
    void inspectWorkspaceCommit(client, cwd)
      .then((data) => {
        if (!cancelled) {
          setSnapshot(data)
          setMessage('')
        }
      })
      .catch((cause) => {
        if (!cancelled) toast.error(cause instanceof Error ? cause.message : String(cause))
      })
    return () => {
      cancelled = true
    }
  }, [open, client, cwd])

  async function runCommit(push: boolean) {
    if (!client || !cwd || busy) return
    setBusy(push ? 'commitPush' : 'commit')
    try {
      let finalMessage = message.trim()
      if (!finalMessage) {
        if (!invocation) throw new Error(t('commit.message_required'))
        finalMessage = await generateWorkspaceCommitMessage(
          client,
          cwd,
          includeUnstaged,
          invocation,
        )
        setMessage(finalMessage)
      }
      await commitWorkspace(client, cwd, finalMessage, includeUnstaged, push)
      toast.success(push ? t('commit.committed_and_pushed') : t('commit.committed'))
      onCompleted()
      onOpenChange(false)
    } catch (cause) {
      toast.error(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setBusy(null)
    }
  }

  async function runPush() {
    if (!client || !cwd || busy) return
    setBusy('push')
    try {
      await pushWorkspace(client, cwd)
      toast.success(t('commit.pushed'))
      onCompleted()
      onOpenChange(false)
    } catch (cause) {
      toast.error(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setBusy(null)
    }
  }

  const additions = includeUnstaged
    ? (snapshot?.additions ?? 0)
    : (snapshot?.staged_additions ?? 0)
  const deletions = includeUnstaged
    ? (snapshot?.deletions ?? 0)
    : (snapshot?.staged_deletions ?? 0)

  return (
    <ModalDialog open={open} onOpenChange={onOpenChange}>
      <div {...stylex.props(styles.header)}>
        <div {...stylex.props(styles.branchRow)}>
          <LauncherIcon name="gitBranch" size="sm" />
          <ModalTitle>{snapshot?.branch ?? t('commit.title')}</ModalTitle>
        </div>
        <IconButton icon="x" size="sm" aria-label={t('actions.close')} onClick={() => onOpenChange(false)} />
      </div>

      <div {...stylex.props(styles.body)}>
        <TextArea
          rows={4}
          value={message}
          onChange={(e) => setMessage(e.target.value)}
          placeholder={t('commit.message_placeholder')}
          disabled={Boolean(busy)}
          autoFocus
          onKeyDown={(e) => {
            if ((e.metaKey || e.ctrlKey) && e.key === 'Enter') {
              e.preventDefault()
              void runCommit(false)
            }
          }}
        />

        <label {...stylex.props(styles.optionRow)}>
          <span {...stylex.props(styles.optionLeft)}>
            <CheckBox
              checked={includeUnstaged}
              onCheckedChange={setIncludeUnstaged}
              disabled={Boolean(busy)}
              aria-label={t('commit.include_unstaged')}
            />
            <span>{t('commit.include_unstaged')}</span>
          </span>
          <span {...stylex.props(styles.stats)}>
            <span>+{additions}</span>
            <span>-{deletions}</span>
          </span>
        </label>

        <div {...stylex.props(styles.actions)}>
          <Button
            variant="primary"
            disabled={
              Boolean(busy) ||
              (includeUnstaged
                ? !(snapshot?.has_staged || snapshot?.has_unstaged)
                : !snapshot?.has_staged)
            }
            xstyle={styles.actionBtn}
            onClick={() => void runCommit(false)}
          >
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
              <LauncherIcon
                name={busy === 'commit' ? 'loaderCircle' : 'gitCommitHorizontal'}
                size="sm"
                spin={busy === 'commit'}
              />
              <span>{t('commit.action')}</span>
            </span>
            <span style={{ fontSize: 11, opacity: 0.7 }}>⌘↩</span>
          </Button>
          <Button
            variant="secondary"
            disabled={
              Boolean(busy) ||
              (includeUnstaged
                ? !(snapshot?.has_staged || snapshot?.has_unstaged)
                : !snapshot?.has_staged)
            }
            xstyle={styles.actionBtn}
            onClick={() => void runCommit(true)}
          >
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
              <LauncherIcon
                name={busy === 'commitPush' ? 'loaderCircle' : 'cloudUpload'}
                size="sm"
                spin={busy === 'commitPush'}
              />
              <span>{t('commit.commit_and_push')}</span>
            </span>
          </Button>
          <Button
            variant="secondary"
            disabled={Boolean(busy) || !snapshot?.can_push}
            xstyle={styles.actionBtn}
            onClick={() => void runPush()}
          >
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
              <LauncherIcon
                name={busy === 'push' ? 'loaderCircle' : 'arrowUpRight'}
                size="sm"
                spin={busy === 'push'}
              />
              <span>{t('commit.push_only')}</span>
            </span>
          </Button>
        </div>

        <span {...stylex.props(styles.hint)}>{t('commit.auto_message_hint')}</span>
      </div>
    </ModalDialog>
  )
}
