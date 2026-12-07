import * as stylex from '@stylexjs/stylex'
import type { GoalOperation, ThreadGoal } from '@launcher/client'
import { useState } from 'react'
import { goalStatusKey, useI18n } from '@/lib/i18n'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { LauncherIcon } from './launcher-icon'
import { Button, IconButton, ModalDialog, ModalTitle, TextArea } from './primitives'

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
  titleRow: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 8,
  },
  pill: {
    paddingBlock: 2,
    paddingInline: 7,
    borderRadius: radii.full,
    backgroundColor: colors.overlay,
    fontSize: fonts.caption,
    color: colors.textSecondary,
    textTransform: 'capitalize',
  },
  body: {
    padding: 16,
    display: 'flex',
    flexDirection: 'column',
    gap: 12,
  },
  footer: {
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 8,
  },
  footerRight: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 6,
  },
})

export function GoalDialog({
  open,
  onOpenChange,
  goal,
  onSubmitOperation,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  goal: ThreadGoal | null
  onSubmitOperation: (operation: GoalOperation) => Promise<void>
}) {
  return (
    <ModalDialog open={open} onOpenChange={onOpenChange}>
      {open ? (
        <GoalDialogBody
          goal={goal}
          onClose={() => onOpenChange(false)}
          onSubmitOperation={onSubmitOperation}
        />
      ) : null}
    </ModalDialog>
  )
}

function GoalDialogBody({
  goal,
  onClose,
  onSubmitOperation,
}: {
  goal: ThreadGoal | null
  onClose: () => void
  onSubmitOperation: (operation: GoalOperation) => Promise<void>
}) {
  const { t } = useI18n()
  const [objective, setObjective] = useState(goal?.objective ?? '')
  const [busy, setBusy] = useState(false)

  async function run(op: GoalOperation) {
    setBusy(true)
    try {
      await onSubmitOperation(op)
      onClose()
    } finally {
      setBusy(false)
    }
  }

  const trimmed = objective.trim()
  const isTerminal = goal?.status === 'complete' || goal?.status === 'budgetLimited'
  const canResume =
    goal?.status === 'paused' || goal?.status === 'blocked' || goal?.status === 'usageLimited'

  return (
    <div
      onKeyDown={(e) => {
        if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && trimmed && !busy) {
          e.preventDefault()
          void run({
            kind: 'set',
            objective: trimmed,
            status: goal?.status ?? 'active',
            replace: false,
          })
        }
      }}
    >
      <div {...stylex.props(styles.header)}>
        <div {...stylex.props(styles.titleRow)}>
          <LauncherIcon name="target" size="sm" />
          <ModalTitle>{t('goal.title')}</ModalTitle>
          {goal ? <span {...stylex.props(styles.pill)}>{t(goalStatusKey(goal.status))}</span> : null}
        </div>
        <IconButton icon="x" size="sm" aria-label={t('actions.close')} onClick={onClose} />
      </div>

      <div {...stylex.props(styles.body)}>
        <TextArea
          rows={4}
          value={objective}
          onChange={(e) => setObjective(e.target.value)}
          placeholder={t('goal.placeholder')}
          autoFocus
          disabled={busy}
        />

        <div {...stylex.props(styles.footer)}>
          <div {...stylex.props(styles.footerRight)}>
            {goal ? (
              <>
                {!isTerminal ? (
                  <Button
                    variant="secondary"
                    size="sm"
                    disabled={busy}
                    onClick={() =>
                      void run({
                        kind: 'set',
                        objective: null,
                        status: canResume ? 'active' : 'paused',
                        replace: false,
                      })
                    }
                  >
                    {canResume ? t('goal.resume') : t('goal.pause')}
                  </Button>
                ) : null}
                <Button
                  variant="destructive"
                  size="sm"
                  disabled={busy}
                  onClick={() => void run({ kind: 'clear' })}
                >
                  {t('goal.clear')}
                </Button>
              </>
            ) : null}
          </div>
          <div {...stylex.props(styles.footerRight)}>
            <Button variant="ghost" size="sm" onClick={onClose}>
              {t('actions.cancel')}
            </Button>
            {goal ? (
              <Button
                variant="secondary"
                size="sm"
                disabled={busy || !trimmed}
                onClick={() =>
                  void run({
                    kind: 'set',
                    objective: trimmed,
                    status: 'active',
                    replace: true,
                  })
                }
              >
                {t('goal.replace')}
              </Button>
            ) : null}
            <Button
              variant="primary"
              size="sm"
              disabled={busy || !trimmed}
              onClick={() =>
                void run({
                  kind: 'set',
                  objective: trimmed,
                  status: goal?.status ?? 'active',
                  replace: false,
                })
              }
            >
              {goal ? t('actions.save') : t('goal.set')}
            </Button>
          </div>
        </div>
      </div>
    </div>
  )
}
