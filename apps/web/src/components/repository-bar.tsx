import * as stylex from '@stylexjs/stylex'
import type { Repository, RepoStatus } from '@launcher/client'
import { toast } from '@ui-sdk/react/toast'
import type { WorkspaceRepositories } from '@/lib/daemon-api'
import { pullBlockedReason, repositoryLabel } from '@/lib/git-review'
import { useI18n } from '@/lib/i18n'
import { colors, fonts } from '@/styles/tokens.stylex'
import { LauncherIcon } from './launcher-icon'
import { ActionMenu, Button, MenuChip } from './primitives'

const styles = stylex.create({
  bar: {
    flexShrink: 0,
    display: 'flex',
    flexWrap: 'wrap',
    alignItems: 'center',
    gap: 6,
    paddingBlock: 6,
    paddingInline: 10,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
    fontSize: fonts.caption,
    color: colors.textSecondary,
  },
  selector: { maxWidth: '100%', minWidth: 0 },
  truncate: {
    minWidth: 0,
    whiteSpace: 'nowrap',
    overflow: 'hidden',
    textOverflow: 'ellipsis',
  },
  actions: {
    marginLeft: 'auto',
    display: 'flex',
    alignItems: 'center',
    flexWrap: 'wrap',
    gap: 4,
  },
  warning: { color: colors.warning },
  blocked: { opacity: 0.6 },
  counts: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 8,
  },
  statGroup: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 4,
  },
  statAdd: {
    color: colors.success,
    fontWeight: 600,
    fontVariantNumeric: 'tabular-nums',
  },
  statDel: {
    color: colors.danger,
    fontWeight: 600,
    fontVariantNumeric: 'tabular-nums',
  },
  statZero: {
    color: colors.textTertiary,
    fontWeight: 600,
    fontVariantNumeric: 'tabular-nums',
  },
})

interface RepositoryBarProps {
  cwd: string
  overview: WorkspaceRepositories
  current?: Repository
  missing: boolean
  unsaved: boolean
  disabled: boolean
  onSelect: (root: string) => void
  onSync: (pull: boolean) => void
  onDiscardAll?: () => void
  onPublish: (root: string, pushOnly: boolean) => void
}

export function RepositoryBar({
  cwd, overview, current, missing, unsaved, disabled, onSelect, onSync, onDiscardAll, onPublish,
}: RepositoryBarProps) {
  const { t } = useI18n()
  const status = current?.status
  const label = current ? repositoryLabel(cwd, current.root) : t('repositories.choose')
  const pullReason = pullBlockedReason(status ?? null, unsaved)
  const pullLabel = pullReason ? t(pullReason) : t('repositories.pull', { repo: label })

  function counts(row: RepoStatus) {
    return `${t('diff.source_uncommitted')} +${row.uncommitted_additions} -${row.uncommitted_deletions} · ${t('diff.source_staged')} +${row.staged_additions} -${row.staged_deletions}`
  }
  function comparison(row: RepoStatus) {
    if (!row.upstream) return t('repositories.no_upstream')
    if (!row.divergence) return t('repositories.no_comparison')
    return `↑${row.divergence[0]} ↓${row.divergence[1]}`
  }
  const items = overview.entries.map(({ root, status: row }) => ({
    id: root,
    label: repositoryLabel(cwd, root),
    description: row ? `${row.branch} · ${counts(row)} · ${comparison(row)}` : t('repositories.failed'),
    selected: root === current?.root,
    onSelect: () => onSelect(root),
  }))

  return (
    <div {...stylex.props(styles.bar)} role="group" aria-label={t('repositories.title')}>
      {items.length > 0 ? (
        <ActionMenu
          sections={[{ label: t('repositories.title'), items }]}
          trigger={
            <MenuChip outlined xstyle={styles.selector} title={current?.root ?? label}>
              <LauncherIcon name="gitBranch" size="xs" />
              <span {...stylex.props(styles.truncate)}>{label}{status ? ` · ${status.branch}` : ''}</span>
              <LauncherIcon name="chevronDown" size="xs" />
            </MenuChip>
          }
        />
      ) : null}
      {overview.incomplete ? <span {...stylex.props(styles.warning)}>{t('repositories.partial')}</span> : null}
      {missing || items.length === 0 ? (
        <span role="status">{t('repositories.unavailable')}</span>
      ) : current && !status ? <span role="status">{t('repositories.failed')}</span> : null}
      {current && status ? (
        <>
          <span
            {...stylex.props(styles.counts)}
            title={t('repositories.changes', {
              uncommitted_add: status.uncommitted_additions,
              uncommitted_del: status.uncommitted_deletions,
              unstaged_add: status.unstaged_additions,
              unstaged_del: status.unstaged_deletions,
              staged_add: status.staged_additions,
              staged_del: status.staged_deletions,
            })}
          >
            <span {...stylex.props(styles.statGroup)}>
              <span>{t('diff.source_uncommitted')}</span>
              <span {...stylex.props(status.uncommitted_additions > 0 ? styles.statAdd : styles.statZero)}>
                +{status.uncommitted_additions}
              </span>
              <span {...stylex.props(status.uncommitted_deletions > 0 ? styles.statDel : styles.statZero)}>
                -{status.uncommitted_deletions}
              </span>
            </span>
            <span {...stylex.props(styles.statGroup)}>
              <span>{t('diff.source_staged')}</span>
              <span {...stylex.props(status.staged_additions > 0 ? styles.statAdd : styles.statZero)}>
                +{status.staged_additions}
              </span>
              <span {...stylex.props(status.staged_deletions > 0 ? styles.statDel : styles.statZero)}>
                -{status.staged_deletions}
              </span>
            </span>
          </span>
          <span title={status.upstream && status.divergence ? t('repositories.comparison', {
            upstream: status.upstream, ahead: status.divergence[0], behind: status.divergence[1],
          }) : status.upstream ?? undefined}>
            {comparison(status)}
          </span>
          <div {...stylex.props(styles.actions)}>
            <Button size="sm" variant="ghost" disabled={disabled}
              title={t('repositories.fetch', { repo: label })} onClick={() => onSync(false)}>
              Fetch
            </Button>
            <Button size="sm" variant="ghost" disabled={disabled}
              aria-disabled={disabled || Boolean(pullReason)}
              aria-label={pullReason ? `Pull · ${pullLabel}` : pullLabel}
              xstyle={pullReason ? styles.blocked : undefined}
              title={pullLabel}
              onClick={() => { if (pullReason) toast.error(pullLabel); else onSync(true) }}>
              Pull
            </Button>
            {onDiscardAll && status.uncommitted > 0 ? (
              <Button size="sm" variant="ghost" disabled={disabled}
                title={t('repositories.discard_all_tip', { repo: label })}
                aria-label={t('repositories.discard_all_tip', { repo: label })}
                onClick={onDiscardAll}>
                <LauncherIcon name="rewind" size="xs" />
                {t('diff.discard_all')}
              </Button>
            ) : null}
            <Button size="sm" variant="primary" disabled={disabled}
              title={t('diff.review_commit', { repo: label })} onClick={() => onPublish(current.root, false)}>
              <LauncherIcon name="gitCommitHorizontal" size="xs" />
              {t('commit.commit')}
            </Button>
            <Button size="sm" disabled={disabled}
              title={t('diff.review_push', { repo: label })} onClick={() => onPublish(current.root, true)}>
              <LauncherIcon name="cloudUpload" size="xs" />
              {t('commit.push')}
            </Button>
          </div>
        </>
      ) : null}
    </div>
  )
}
