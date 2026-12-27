import * as stylex from '@stylexjs/stylex'
import type { AgentInvocation, CommitSnapshot } from '@launcher/client'
import { toast } from '@ui-sdk/react/toast'
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { useGitOperation } from '@/hooks/use-git-operation'
import {
  commitControls,
  commitFailure,
  commitPreviewMismatch,
  commitSucceededBeforePush,
  commitTargetChanged,
  type CommitAction,
} from '@/lib/commit-dialog-state'
import {
  commitWorkspace,
  generateWorkspaceCommitMessage,
  inspectWorkspaceCommit,
  pushWorkspace,
} from '@/lib/daemon-api'
import { daemonScopeKey } from '@/lib/connection'
import { useDaemon } from '@/lib/daemon-context'
import { repositoryLabel } from '@/lib/git-review'
import { useI18n } from '@/lib/i18n'
import { usePrimaryShortcut } from '@/lib/platform'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { LauncherIcon } from './launcher-icon'
import { Button, CheckBox, IconButton, ModalDialog, ModalTitle, TextArea } from './primitives'

const styles = stylex.create({
  header: {
    height: 44,
    flexShrink: 0,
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
  truncate: {
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  path: {
    overflowWrap: 'anywhere',
    fontFamily: fonts.mono,
    fontSize: fonts.caption,
    color: colors.textSecondary,
  },
  body: {
    padding: 16,
    display: 'flex',
    flexDirection: 'column',
    gap: 12,
    overflowY: 'auto',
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
    flexShrink: 0,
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
    flexShrink: 0,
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
    color: colors.textSecondary,
  },
  error: {
    color: colors.danger,
    fontSize: fonts.subhead,
  },
  actionLabel: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 8,
  },
})

interface CommitDialogProps {
  open: boolean
  onOpenChange: (open: boolean) => void
  cwd: string | null
  repository?: string | null
  /** Canonical checkout for locking a workspace opened inside a repository. */
  checkoutRoot?: string | null
  pushOnly?: boolean
  invocation: AgentInvocation | null
  onCompleted: () => void
}

export function CommitDialog({ open, cwd, ...props }: CommitDialogProps) {
  const { config } = useDaemon()
  return (
    <ModalDialog open={open} onOpenChange={props.onOpenChange}>
      {open ? (
        <CommitDialogBody
          key={JSON.stringify([daemonScopeKey(config), cwd, props.repository, props.pushOnly])}
          cwd={cwd}
          {...props}
        />
      ) : null}
    </ModalDialog>
  )
}

function CommitDialogBody({
  cwd,
  repository = null,
  checkoutRoot,
  pushOnly: initialPushOnly = false,
  invocation,
  onOpenChange,
  onCompleted,
}: Omit<CommitDialogProps, 'open'>) {
  const { t } = useI18n()
  const shortcut = usePrimaryShortcut('⌘↩', 'Ctrl+Enter')
  const { client, phase, connectionCount } = useDaemon()
  const { busy: repositoryBusy, run } = useGitOperation(client, repository ?? checkoutRoot ?? cwd)
  const review = repository !== null
  const connected = phase === 'connected' && Boolean(client)
  const connection = useMemo(
    () => connected ? { client, connectionCount } : null,
    [client, connectionCount, connected],
  )
  const activeDialog = useRef<typeof connection>(null)
  const originalTarget = useRef<CommitSnapshot | null>(null)
  const submitting = useRef(false)
  const [pending, setPending] = useState<CommitAction | null>(null)
  // Re-inspect after another local action releases the checkout lock.
  const externalOperation = repositoryBusy && !pending
  const scope = useMemo(() => ({ connection, externalOperation }), [connection, externalOperation])
  const [preview, setPreview] = useState<{
    scope: typeof scope
    result: CommitSnapshot | 'error'
  } | null>(null)
  const inspection = preview?.scope === scope ? preview.result : null
  const snapshot = inspection === 'error' ? null : inspection
  const [message, setMessage] = useState('')
  const [includeUnstaged, setIncludeUnstaged] = useState(!review)
  const [pushOnly, setPushOnly] = useState(initialPushOnly)
  const [generating, setGenerating] = useState(false)
  const [failure, setFailure] = useState<string | null>(null)
  const busy = pending !== null || repositoryBusy
  const targetChanged = failure === 'commit.target_changed'
  const controls = commitControls(snapshot, repository, includeUnstaged, pushOnly)

  useLayoutEffect(() => {
    // A reconnect preserves the draft and push-only retry, but never a
    // pending generator's authority to write or the old inspection.
    activeDialog.current = connection
    return () => { activeDialog.current = null }
  }, [connection])

  useEffect(() => {
    if (busy || inspection !== null || !connected || !client || !cwd) return
    let cancelled = false
    void inspectWorkspaceCommit(client, cwd, repository)
      .then((data) => {
        if (cancelled) return
        originalTarget.current ??= data
        if (commitTargetChanged(originalTarget.current, data)) setFailure('commit.target_changed')
        setPreview({ scope, result: data })
      })
      .catch(() => {
        if (!cancelled) setPreview({ scope, result: 'error' })
      })
    return () => {
      cancelled = true
    }
  }, [client, connected, cwd, repository, inspection, busy, scope])

  async function submit(action: CommitAction) {
    const dialog = activeDialog.current
    if (!dialog || !client || !cwd || !snapshot || targetChanged ||
        busy || submitting.current || !controls[action]) return
    if (!snapshot.revision || (action !== 'push' && controls.includeUnstaged &&
        !client.daemonInfo?.capabilities.includes('guardedCommit'))) {
      setFailure('commit.target_changed')
      return
    }
    const needsMessage = action !== 'push' && !message.trim()
    if (needsMessage && !invocation) {
      setFailure('commit.agent_unavailable')
      return
    }
    submitting.current = true
    setPending(action)
    setFailure(null)
    const target = repositoryLabel(cwd, repository ?? checkoutRoot ?? cwd)
    let attemptedGit = false
    let validating = false
    try {
      await run(async () => {
        let text = message.trim()
        if (needsMessage && invocation) {
          setGenerating(true)
          text = (await generateWorkspaceCommitMessage(
            client, cwd, controls.includeUnstaged, invocation, repository,
          )).trim()
          if (activeDialog.current !== dialog) return
          setGenerating(false)
          if (!text) throw new Error('Empty commit message')
        }
        // A slow generator or another client can change the checkout while
        // the dialog is open. Never replace the user-confirmed revision with
        // the result of this additional working-tree / legacy check.
        if (!snapshot.revision || (action !== 'push' && controls.includeUnstaged)) {
          validating = true
          const current = await inspectWorkspaceCommit(client, cwd, repository)
          if (activeDialog.current !== dialog) return
          validating = false
          const mismatch = commitPreviewMismatch(snapshot, current, action, controls.includeUnstaged)
          if (mismatch) {
            setFailure(mismatch)
            setPreview({ scope, result: current })
            return
          }
        }
        attemptedGit = true
        if (action === 'push') {
          await pushWorkspace(client, cwd, repository, snapshot.revision)
        } else {
          if (needsMessage) setMessage(text)
          await commitWorkspace(
            client, cwd, text, controls.includeUnstaged, action === 'commitPush', repository, snapshot.revision,
          )
        }
      })
      if (!attemptedGit) return
      const success = action === 'push' ? t('commit.pushed')
        : action === 'commitPush' ? t('commit.committed_and_pushed') : t('commit.committed')
      toast.success(`${target} · ${success}`)
      if (activeDialog.current === dialog) onOpenChange(false)
    } catch (cause) {
      const gitError = commitFailure(action, cause)
      const reason = gitError === 'repositories.busy' ? gitError
        : validating ? 'repositories.unavailable'
        : needsMessage && !attemptedGit ? 'commit.agent_unavailable'
        : gitError
      // Keep the push-only restriction even if the connection disappeared
      // between a successful commit and delivery of the push failure.
      const committed = attemptedGit && commitSucceededBeforePush(action, cause)
      if (committed) setPushOnly(true)
      if (activeDialog.current !== dialog) {
        if (attemptedGit) {
          const detail = committed && reason === 'commit.target_changed'
            ? `${t('commit.push_failed_after_commit')} ${t(reason)}` : t(reason)
          toast.error(`${target} · ${detail}`)
        }
        return
      }
      if (validating) setPreview({ scope, result: 'error' })
      setFailure(reason)
    } finally {
      submitting.current = false
      setPending(null)
      setGenerating(false)
      if (attemptedGit) {
        setPreview(null)
        onCompleted()
      }
    }
  }

  const actions: CommitAction[] = pushOnly ? ['push']
    : review ? ['commit', 'commitPush'] : ['commit', 'commitPush', 'push']
  const labels = {
    commit: pending === 'commit' ? t('commit.committing') : t('commit.action'),
    commitPush: pending === 'commitPush' ? t('commit.committing_and_pushing') : t('commit.commit_and_push'),
    push: pending === 'push' ? t('commit.pushing') : t('commit.push_only'),
  }
  const error = failure && (pushOnly && !initialPushOnly && targetChanged
    ? `${t('commit.push_failed_after_commit')} ${t(failure)}`
    : t(failure))
  let hint: string | null = null
  if (!cwd) hint = t('commit.no_workspace')
  else if (!connected) hint = t('web.daemon_connection_closed')
  else if (inspection === 'error') hint = t('repositories.unavailable')
  else if (!snapshot) hint = t('common.loading')
  else if (targetChanged) hint = null
  else if (pushOnly) hint = controls.push ? t('commit.confirm_push') : t('commit.push_unavailable')
  else if (review && !controls.commit) hint = t('commit.stage_first')
  else if (!snapshot.has_staged && !snapshot.has_unstaged) hint = t('commit.no_changes')

  return (
    <>
      <div {...stylex.props(styles.header)}>
        <div {...stylex.props(styles.branchRow)}>
          <LauncherIcon name="gitBranch" size="sm" />
          <ModalTitle xstyle={styles.truncate}>{snapshot?.branch ?? t('commit.title')}</ModalTitle>
        </div>
        <IconButton icon="x" size="sm" aria-label={t('actions.close')} onClick={() => onOpenChange(false)} />
      </div>

      <div
        {...stylex.props(styles.body)}
        onKeyDown={(event) => {
          if ((event.metaKey || event.ctrlKey) && event.key === 'Enter' && !event.nativeEvent.isComposing) {
            event.preventDefault()
            void submit(pushOnly ? 'push' : 'commit')
          }
        }}
      >
        {(repository ?? checkoutRoot) && <div {...stylex.props(styles.path)}>{repository ?? checkoutRoot}</div>}
        {!pushOnly && (
          <TextArea
            rows={4}
            value={message}
            onChange={(e) => {
              setMessage(e.target.value)
              if (!targetChanged) setFailure(null)
            }}
            aria-label={t('commit.message')}
            placeholder={invocation ? t('commit.message_placeholder') : t('commit.message')}
            disabled={busy}
            autoFocus
          />
        )}

        {hint && hint !== error && <div role="status" {...stylex.props(styles.hint)}>{hint}</div>}
        {inspection === 'error' && connected && (
          <Button onClick={() => {
            setPreview(null)
            if (failure === 'repositories.unavailable') setFailure(null)
          }}>
            {t('actions.retry')}
          </Button>
        )}
        {!pushOnly && (!review || snapshot?.has_staged) && (
          <label {...stylex.props(styles.optionRow)}>
            <span {...stylex.props(styles.optionLeft)}>
              {!review && (
                <CheckBox
                  checked={includeUnstaged}
                  onCheckedChange={(checked) => {
                    setIncludeUnstaged(checked)
                    if (!targetChanged) setFailure(null)
                  }}
                  disabled={busy}
                  aria-label={t('commit.include_unstaged')}
                />
              )}
              <span>{review ? t('commit.staged_only') : t('commit.include_unstaged')}</span>
            </span>
            {snapshot && (
              <span {...stylex.props(styles.stats)}>
                <span>+{controls.additions}</span>
                <span>−{controls.deletions}</span>
              </span>
            )}
          </label>
        )}
        {error && <div role="alert" {...stylex.props(styles.error)}>{error}</div>}
        {controls.destination && (
          <div {...stylex.props(styles.path)}>
            <LauncherIcon name="cloudUpload" size="sm" /> {controls.destination}
          </div>
        )}
        <div {...stylex.props(styles.actions)}>
          {actions.map((action, index) => {
            const active = pending === action
            const label = active && generating ? t('commit.generating_message') : labels[action]
            return (
              <Button
                key={action}
                variant={index === 0 ? 'primary' : 'secondary'}
                disabled={!connected || busy || targetChanged || !controls[action]}
                xstyle={styles.actionBtn}
                onClick={() => void submit(action)}
              >
                <span {...stylex.props(styles.actionLabel)}>
                  <LauncherIcon
                    name={active ? 'loaderCircle' : action === 'commit' ? 'gitCommitHorizontal' : 'cloudUpload'}
                    size="sm"
                    spin={active}
                  />
                  <span>{label}</span>
                </span>
                {index === 0 && <span>{shortcut}</span>}
              </Button>
            )
          })}
        </div>
      </div>
    </>
  )
}
