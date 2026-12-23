import * as stylex from '@stylexjs/stylex'
import { unreadSessions } from '@launcher/client'
import type { AgentSession, DaemonSettings, Project, ProviderKind } from '@launcher/client'
import { useEffect, useMemo, useRef, useState, type KeyboardEvent } from 'react'
import { Virtuoso } from 'react-virtuoso'
import { useWorkspaceBranches } from '@/hooks/use-daemon-data'
import { useAppearance } from '@/lib/appearance'
import { displayTitle } from '@/lib/daemon-api'
import { useI18n } from '@/lib/i18n'
import {
  providerSettingsPage,
  type SettingsPageId,
} from '@/lib/router'
import {
  groupSessions,
  groupSessionsByProject,
  nextSidebarUpdateDelay,
  projectSidebarRows,
  sessionTimeLabel,
  sidebarRows,
  type DateGroup,
  type SidebarListRow,
} from '@/lib/sidebar-presentation'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { LauncherIcon, ProviderIcon, PROVIDERS, type LauncherIconName } from './launcher-icon'
import {
  ActionMenu,
  ContextMenuSurface,
  HintTooltip,
  IconButton,
  TextField,
  type ActionMenuSection,
} from './primitives'

const styles = stylex.create({
  shell: {
    height: '100%',
    display: 'flex',
    flexDirection: 'column',
    backgroundColor: colors.sidebar,
    color: colors.text,
    flexShrink: 0,
    userSelect: 'none',
    minWidth: 0,
    overflow: 'hidden',
  },
  titlebar: {
    height: 36,
    paddingInline: 6,
    display: 'flex',
    alignItems: 'center',
    gap: 2,
    flexShrink: 0,
  },
  titlebarSpacer: {
    flex: 1,
  },
  pinnedHeader: {
    paddingInline: 6,
    paddingBottom: 10,
    display: 'flex',
    flexDirection: 'column',
    gap: 2,
    flexShrink: 0,
  },
  navRow: {
    display: 'flex',
    alignItems: 'center',
    gap: 8,
    height: 32,
    paddingInline: 8,
    borderRadius: radii.sm,
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.sidebarItemHover,
      ':active': colors.sidebarItemActive,
    },
    color: colors.textSecondary,
    fontSize: fonts.body,
    lineHeight: fonts.bodyLine,
    cursor: 'pointer',
    width: '100%',
    textAlign: 'left',
    outline: 'none',
    transitionProperty: 'background-color, color, transform',
    transitionDuration: '120ms',
    transitionTimingFunction: 'cubic-bezier(0.22, 1, 0.36, 1)',
    transform: {
      default: 'scale(1)',
      ':active': 'scale(0.99)',
    },
    ':focus-visible': {
      boxShadow: `inset 0 0 0 1px ${colors.accent}`,
    },
  },
  navRowActive: {
    backgroundColor: colors.sidebarItemBg,
    color: colors.text,
    fontWeight: 500,
  },
  navIconSlot: {
    width: 20,
    height: 20,
    display: 'inline-flex',
    alignItems: 'center',
    justifyContent: 'center',
    flexShrink: 0,
    color: colors.textTertiary,
  },
  navIconActive: {
    color: colors.text,
  },
  navLabel: {
    flex: 1,
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  listWrap: {
    flex: 1,
    minHeight: 0,
    display: 'flex',
    flexDirection: 'column',
    borderTopWidth: 1,
    borderTopStyle: 'solid',
    borderTopColor: 'transparent',
  },
  listScrolled: {
    borderTopColor: colors.border,
  },
  listHeaderRow: {
    height: 28,
    paddingInline: 10,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 4,
    flexShrink: 0,
  },
  listHeaderTitle: {
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    fontWeight: 600,
    color: colors.textTertiary,
  },
  listHeaderActions: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 2,
  },
  groupHeader: {
    height: 28,
    marginInline: 6,
    paddingInline: 8,
    borderRadius: radii.sm,
    display: 'flex',
    alignItems: 'center',
    gap: 6,
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    fontWeight: 600,
    color: colors.textTertiary,
    cursor: 'pointer',
    transitionProperty: 'background-color, color',
    transitionDuration: '120ms',
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.sidebarItemHover,
    },
  },
  projectHeader: {
    height: 30,
    marginInline: 6,
    paddingInline: 8,
    borderRadius: radii.sm,
    display: 'flex',
    alignItems: 'center',
    gap: 7,
    fontSize: fonts.body,
    lineHeight: fonts.bodyLine,
    fontWeight: 500,
    color: colors.textSecondary,
    cursor: 'pointer',
    transitionProperty: 'background-color, color',
    transitionDuration: '120ms',
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.sidebarItemHover,
    },
  },
  projectHeaderLabel: {
    flex: 1,
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  sessionRowWrap: {
    position: 'relative',
    paddingInline: 6,
    paddingBlock: 1,
  },
  sessionIndentedWrap: {
    paddingLeft: 26,
  },
  treeLine: {
    position: 'absolute',
    left: 19,
    top: 0,
    bottom: 0,
    width: 1,
    backgroundColor: colors.border,
    pointerEvents: 'none',
  },
  sessionCard: {
    display: 'flex',
    flexDirection: 'column',
    justifyContent: 'center',
    gap: 3,
    minHeight: 51,
    paddingBlock: 7,
    paddingInline: 10,
    borderRadius: radii.sm,
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.sidebarItemHover,
      ':active': colors.sidebarItemActive,
    },
    cursor: 'pointer',
    width: '100%',
    textAlign: 'left',
    outline: 'none',
    transitionProperty: 'background-color, transform',
    transitionDuration: '120ms',
    transitionTimingFunction: 'cubic-bezier(0.22, 1, 0.36, 1)',
    transform: {
      default: 'scale(1)',
      ':active': 'scale(0.99)',
    },
    ':focus-visible': {
      boxShadow: `inset 0 0 0 1px ${colors.accent}`,
    },
  },
  sessionCardSelected: {
    backgroundColor: colors.sidebarItemBg,
  },
  sessionTop: {
    display: 'flex',
    alignItems: 'center',
    gap: 6,
    minWidth: 0,
  },
  sessionTitle: {
    flex: 1,
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
    fontSize: fonts.body,
    lineHeight: fonts.bodyLine,
    color: colors.text,
    fontWeight: 400,
  },
  sessionTitleSelected: {
    fontWeight: 500,
  },
  sessionBottom: {
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 8,
    minWidth: 0,
  },
  sessionDetail: {
    flex: 1,
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    color: colors.textTertiary,
  },
  sessionTime: {
    fontSize: fonts.caption,
    lineHeight: fonts.captionLine,
    color: colors.textTertiary,
    flexShrink: 0,
    fontVariantNumeric: 'tabular-nums',
  },
  showMoreRow: {
    position: 'relative',
    height: 30,
    paddingLeft: 26,
    paddingRight: 6,
    display: 'flex',
    alignItems: 'center',
  },
  showMoreBtn: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 6,
    height: 26,
    paddingInline: 8,
    borderRadius: radii.sm,
    fontSize: fonts.subhead,
    color: {
      default: colors.textTertiary,
      ':hover': colors.text,
    },
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.sidebarItemHover,
    },
    cursor: 'pointer',
    transitionProperty: 'background-color, color',
    transitionDuration: '120ms',
  },
  spacer: {
    height: 8,
  },
  footer: {
    height: 36,
    paddingInline: 6,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 6,
    flexShrink: 0,
  },
  statusDot: {
    width: 7,
    height: 7,
    borderRadius: radii.full,
    backgroundColor: colors.success,
    marginRight: 6,
  },
  settingsScroll: {
    flex: 1,
    minHeight: 0,
    overflowY: 'auto',
    paddingInline: 6,
    paddingBottom: 12,
    display: 'flex',
    flexDirection: 'column',
    gap: 2,
  },
  settingsSectionHead: {
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    paddingTop: 12,
    paddingBottom: 4,
    paddingInline: 8,
    fontSize: fonts.caption,
    lineHeight: fonts.captionLine,
    fontWeight: 600,
    color: colors.textTertiary,
    textTransform: 'uppercase',
    letterSpacing: '0.04em',
  },
  providerSubHead: {
    paddingTop: 6,
    paddingBottom: 2,
    paddingInline: 8,
    fontSize: fonts.caption,
    lineHeight: fonts.captionLine,
    color: colors.textGhost,
  },
  emptyHint: {
    padding: 16,
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    color: colors.textGhost,
    textAlign: 'center',
  },
  renameWrap: {
    paddingInline: 6,
    paddingBlock: 4,
  },
  statusIconAccent: {
    color: colors.accent,
  },
  statusIconWarning: {
    color: colors.warning,
  },
  statusIconSecondary: {
    color: colors.textSecondary,
  },
  statusIconDanger: {
    color: colors.danger,
  },
  providerDimDisabled: {
    opacity: 0.55,
  },
  providerDimUninstalled: {
    opacity: 0.38,
  },
})

const DATE_GROUP_KEYS: Record<DateGroup, string> = {
  today: 'sidebar.today',
  yesterday: 'sidebar.yesterday',
  week: 'sidebar.this_week',
  month: 'sidebar.this_month',
  year: 'sidebar.this_year',
  more: 'sidebar.more',
}

export interface SidebarProps {
  width: number
  mode: 'workspace' | 'settings'
  activeSettingsPage: SettingsPageId | null
  projects: Project[]
  sessions: AgentSession[]
  projectlessRoot?: string | null
  projectBranches?: Record<string, string | null>
  providersRefreshing?: boolean
  selectedSessionId: string | null
  settings: DaemonSettings | undefined
  providerInstalled: Partial<Record<ProviderKind, boolean>>
  canGoBack: boolean
  canGoForward: boolean
  onToggleSidebar: () => void
  onGoBack: () => void
  onGoForward: () => void
  onOpenCommandPalette: () => void
  onNewTask: (projectId?: string) => void
  onCreateProjectless?: () => void
  onSelectSession: (sessionId: string) => void
  onRenameSession: (sessionId: string, title: string) => void
  onDeleteSession: (sessionId: string) => void
  onAddProject: () => void
  onOpenSettings: (page: SettingsPageId) => void
  onBackFromSettings: () => void
  onRefreshProviders?: () => void
}

// Observe the active workspace's cached branch. Sidebar rows never initiate Git
// requests and never save a possibly stale session just to change a label.
function WorkspaceDetail({ session, path, fallback }: {
  session: AgentSession
  path?: string
  fallback?: string | null
}) {
  const workspace = session.workspace
  const cwd = workspace?.kind === 'worktree' ? workspace.path : path
  const { data } = useWorkspaceBranches(cwd, true)
  let branch = data?.current ?? data?.detached_head
  if (data === undefined) branch = workspace?.kind === 'worktree' ? workspace.branch : fallback
  if (data !== null && workspace?.kind === 'newWorktree') branch = workspace.baseBranch ?? data?.default_branch ?? branch
  const detail = branch ?? PROVIDERS.find((p) => p.id === session.provider)?.shortName ?? session.provider
  return (
    <>
      {branch ? <LauncherIcon name="gitBranch" size="xs" /> : null}
      <span style={{ overflow: 'hidden', textOverflow: 'ellipsis' }}>{detail}</span>
    </>
  )
}

export function Sidebar({
  width,
  mode,
  activeSettingsPage,
  projects,
  sessions,
  projectlessRoot = null,
  projectBranches,
  providersRefreshing = false,
  selectedSessionId,
  settings,
  providerInstalled,
  canGoBack,
  canGoForward,
  onToggleSidebar,
  onGoBack,
  onGoForward,
  onOpenCommandPalette,
  onNewTask,
  onCreateProjectless,
  onSelectSession,
  onRenameSession,
  onDeleteSession,
  onAddProject,
  onOpenSettings,
  onBackFromSettings,
  onRefreshProviders,
}: SidebarProps) {
  const unread = useMemo(() => unreadSessions(settings), [settings])
  const { t } = useI18n()
  const { sidebarGrouping, sidebarOrdering, setSidebarGrouping, setSidebarOrdering } =
    useAppearance()
  const [collapsedDates, setCollapsedDates] = useState<Set<DateGroup>>(() => new Set())
  const [collapsedProjects, setCollapsedProjects] = useState<Set<string>>(() => new Set())
  const [expandedProjectExtra, setExpandedProjectExtra] = useState<Map<string, number>>(
    () => new Map(),
  )
  const [renamingId, setRenamingId] = useState<string | null>(null)
  const [renameDraft, setRenameDraft] = useState('')
  const [scrolled, setScrolled] = useState(false)
  const [nowSeconds, setNowSeconds] = useState(() => Math.floor(Date.now() / 1_000))
  const renameInputRef = useRef<HTMLInputElement>(null)

  // Smart timer matching desktop's `schedule_time_label_wake` — sleeps until the next
  // minute/hour/midnight boundary unless a session is actively working.
  useEffect(() => {
    if (mode === 'settings') return
    const delaySeconds = nextSidebarUpdateDelay(sessions, nowSeconds)
    const timer = window.setTimeout(() => {
      setNowSeconds(Math.floor(Date.now() / 1_000))
    }, delaySeconds * 1_000)
    return () => window.clearTimeout(timer)
  }, [mode, sessions, nowSeconds])

  useEffect(() => {
    if (renamingId) {
      renameInputRef.current?.focus()
      renameInputRef.current?.select()
    }
  }, [renamingId])

  const projectPaths = useMemo(() => new Map(projects.map((p) => [p.id, p.path])), [projects])
  const rows = useMemo<SidebarListRow[]>(() => {
    if (sidebarGrouping === 'project') {
      const groups = groupSessionsByProject(
        projects,
        sessions,
        sidebarOrdering,
        t('project.none'),
        projectlessRoot,
      )
      return projectSidebarRows(groups, collapsedProjects, expandedProjectExtra, nowSeconds)
    }
    const groups = groupSessions(
      projects,
      sessions,
      new Date(nowSeconds * 1_000),
      t('project.unknown'),
      t('project.none'),
      sidebarOrdering,
      projectlessRoot,
    )
    return sidebarRows(groups, collapsedDates).filter((row) => row.kind !== 'search')
  }, [
    sidebarGrouping,
    sidebarOrdering,
    projects,
    sessions,
    projectlessRoot,
    collapsedProjects,
    collapsedDates,
    expandedProjectExtra,
    nowSeconds,
    t,
  ])

  const filterMenuSections = useMemo<ActionMenuSection[]>(
    () => [
      {
        id: 'group',
        label: t('sidebar.group_by'),
        items: [
          {
            id: 'group-project',
            label: t('sidebar.group_project'),
            icon: 'folder',
            selected: sidebarGrouping === 'project',
            onSelect: () => setSidebarGrouping('project'),
          },
          {
            id: 'group-updated',
            label: t('sidebar.group_updated'),
            icon: 'list',
            selected: sidebarGrouping === 'updated',
            onSelect: () => setSidebarGrouping('updated'),
          },
        ],
      },
      {
        id: 'order',
        label: t('sidebar.sort_by'),
        items: [
          {
            id: 'order-newest',
            label: t('sidebar.sort_newest'),
            selected: sidebarOrdering === 'newest',
            onSelect: () => setSidebarOrdering('newest'),
          },
          {
            id: 'order-oldest',
            label: t('sidebar.sort_oldest'),
            selected: sidebarOrdering === 'oldest',
            onSelect: () => setSidebarOrdering('oldest'),
          },
        ],
      },
    ],
    [sidebarGrouping, sidebarOrdering, setSidebarGrouping, setSidebarOrdering, t],
  )

  const disabledProviders = settings?.disabled_providers
  const categorizedProviders = useMemo(() => {
    const disabledList = disabledProviders ?? []
    const enabled: ProviderKind[] = []
    const disabled: ProviderKind[] = []
    const notInstalled: ProviderKind[] = []
    for (const provider of PROVIDERS) {
      const installed = providerInstalled[provider.id]
      if (installed !== true) {
        notInstalled.push(provider.id)
      } else if (disabledList.includes(provider.id)) {
        disabled.push(provider.id)
      } else {
        enabled.push(provider.id)
      }
    }
    return { enabled, disabled, notInstalled }
  }, [disabledProviders, providerInstalled])

  function startRename(session: AgentSession) {
    setRenamingId(session.id)
    setRenameDraft(displayTitle(session, t('session.new_task')))
  }

  function commitRename(sessionId: string) {
    const trimmed = renameDraft.trim()
    setRenamingId(null)
    if (trimmed) onRenameSession(sessionId, trimmed)
  }

  function handleRenameKey(event: KeyboardEvent<HTMLInputElement>, sessionId: string) {
    if (event.key === 'Enter') {
      event.preventDefault()
      commitRename(sessionId)
    } else if (event.key === 'Escape') {
      event.preventDefault()
      setRenamingId(null)
    }
  }

  return (
    <aside {...stylex.props(styles.shell)} style={{ width }} aria-label={t('sidebar.tasks')}>
      <div {...stylex.props(styles.titlebar)}>
        <HintTooltip label={t('shortcuts.toggle_sidebar')} shortcut="mod+b">
          <IconButton
            icon="panelLeft"
            size="md"
            aria-label={t('shortcuts.toggle_sidebar')}
            onClick={onToggleSidebar}
          />
        </HintTooltip>
        <HintTooltip label={t('actions.back')} shortcut="mod+[">
          <IconButton
            icon="arrowLeft"
            size="md"
            aria-label={t('actions.back')}
            disabled={!canGoBack}
            onClick={onGoBack}
          />
        </HintTooltip>
        <HintTooltip label={t('actions.forward')} shortcut="mod+]">
          <IconButton
            icon="arrowRight"
            size="md"
            aria-label={t('actions.forward')}
            disabled={!canGoForward}
            onClick={onGoForward}
          />
        </HintTooltip>
        <div {...stylex.props(styles.titlebarSpacer)} />
        <HintTooltip label={t('palette.open')} shortcut="mod+k">
          <IconButton
            icon="search"
            size="md"
            aria-label={t('palette.open')}
            onClick={onOpenCommandPalette}
          />
        </HintTooltip>
      </div>

      {mode === 'settings' ? (
        <>
          <div {...stylex.props(styles.pinnedHeader)}>
            <SidebarNavItem
              icon="arrowLeft"
              label={t('actions.back')}
              onClick={onBackFromSettings}
            />
          </div>
          <div {...stylex.props(styles.settingsScroll)}>
            <SidebarNavItem
              icon="settings"
              label={t('settings.general')}
              active={activeSettingsPage === 'general'}
              onClick={() => onOpenSettings('general')}
            />
            <SidebarNavItem
              icon="appearance"
              label={t('settings.appearance')}
              active={activeSettingsPage === 'appearance'}
              onClick={() => onOpenSettings('appearance')}
            />
            <SidebarNavItem
              icon="server"
              label="launcher-daemon"
              active={activeSettingsPage === 'daemon'}
              onClick={() => onOpenSettings('daemon')}
            />

            <div {...stylex.props(styles.settingsSectionHead)}>
              <span>{t('settings.providers')}</span>
              {onRefreshProviders ? (
                <IconButton
                  icon={providersRefreshing ? 'loaderCircle' : 'rotateCw'}
                  size="xs"
                  disabled={providersRefreshing}
                  spin={providersRefreshing}
                  aria-label={t('actions.refresh')}
                  onClick={onRefreshProviders}
                />
              ) : null}
            </div>

            {categorizedProviders.enabled.length > 0 ? (
              <>
                {categorizedProviders.enabled.map((kind) => {
                  const meta = PROVIDERS.find((p) => p.id === kind)!
                  const page = providerSettingsPage(kind)
                  return (
                    <button
                      key={kind}
                      type="button"
                      onClick={() => onOpenSettings(page)}
                      {...stylex.props(
                        styles.navRow,
                        activeSettingsPage === page && styles.navRowActive,
                      )}
                    >
                      <span {...stylex.props(styles.navIconSlot)}>
                        <ProviderIcon provider={kind} size="md" />
                      </span>
                      <span {...stylex.props(styles.navLabel)}>{meta.name}</span>
                    </button>
                  )
                })}
              </>
            ) : null}

            {categorizedProviders.disabled.length > 0 ? (
              <>
                <div {...stylex.props(styles.providerSubHead)}>{t('providers.disabled')}</div>
                {categorizedProviders.disabled.map((kind) => {
                  const meta = PROVIDERS.find((p) => p.id === kind)!
                  const page = providerSettingsPage(kind)
                  return (
                    <button
                      key={kind}
                      type="button"
                      onClick={() => onOpenSettings(page)}
                      {...stylex.props(
                        styles.navRow,
                        styles.providerDimDisabled,
                        activeSettingsPage === page && styles.navRowActive,
                      )}
                    >
                      <span {...stylex.props(styles.navIconSlot)}>
                        <ProviderIcon provider={kind} size="md" />
                      </span>
                      <span {...stylex.props(styles.navLabel)}>{meta.name}</span>
                    </button>
                  )
                })}
              </>
            ) : null}

            {categorizedProviders.notInstalled.length > 0 ? (
              <>
                <div {...stylex.props(styles.providerSubHead)}>{t('providers.not_installed')}</div>
                {categorizedProviders.notInstalled.map((kind) => {
                  const meta = PROVIDERS.find((p) => p.id === kind)!
                  const page = providerSettingsPage(kind)
                  return (
                    <button
                      key={kind}
                      type="button"
                      onClick={() => onOpenSettings(page)}
                      {...stylex.props(
                        styles.navRow,
                        styles.providerDimUninstalled,
                        activeSettingsPage === page && styles.navRowActive,
                      )}
                    >
                      <span {...stylex.props(styles.navIconSlot)}>
                        <ProviderIcon provider={kind} size="md" />
                      </span>
                      <span {...stylex.props(styles.navLabel)}>{meta.name}</span>
                    </button>
                  )
                })}
              </>
            ) : null}
          </div>
        </>
      ) : (
        <>
          <div {...stylex.props(styles.pinnedHeader)}>
            <SidebarNavItem
              icon="compose"
              label={t('sidebar.new_task')}
              onClick={() => onNewTask()}
            />
            <SidebarNavItem
              icon="chartColumn"
              label={t('settings.usage')}
              active={activeSettingsPage === 'usage'}
              onClick={() => onOpenSettings('usage')}
            />
            <SidebarNavItem
              icon="chartQuota"
              label={t('settings.quota')}
              active={activeSettingsPage === 'quota'}
              onClick={() => onOpenSettings('quota')}
            />
          </div>

          <div {...stylex.props(styles.listWrap, scrolled && styles.listScrolled)}>
            <div {...stylex.props(styles.listHeaderRow)}>
              <span {...stylex.props(styles.listHeaderTitle)}>{t('sidebar.tasks')}</span>
              <div {...stylex.props(styles.listHeaderActions)}>
                <ActionMenu
                  sections={filterMenuSections}
                  align="end"
                  trigger={
                    <IconButton
                      icon="listFilter"
                      size="sm"
                      aria-label={t('sidebar.group_by')}
                    />
                  }
                />
                <HintTooltip label={t('sidebar.add_project')}>
                  <IconButton
                    icon="folderNew"
                    size="sm"
                    aria-label={t('sidebar.add_project')}
                    onClick={onAddProject}
                  />
                </HintTooltip>
              </div>
            </div>

            {rows.length === 0 ? (
              <div {...stylex.props(styles.emptyHint)}>{t('sidebar.no_tasks')}</div>
            ) : (
              <Virtuoso
                style={{ flex: 1, minHeight: 0 }}
                data={rows}
                atTopStateChange={(atTop) => setScrolled(!atTop)}
                computeItemKey={(_index, row) => row.key}
                itemContent={(_index, row) => {
                  if (row.kind === 'spacer') {
                    return <div {...stylex.props(styles.spacer)} />
                  }
                  if (row.kind === 'group') {
                    return (
                      <div
                        role="button"
                        tabIndex={0}
                        onClick={() => {
                          setCollapsedDates((prev) => {
                            const next = new Set(prev)
                            if (next.has(row.group.id)) next.delete(row.group.id)
                            else next.add(row.group.id)
                            return next
                          })
                        }}
                        onKeyDown={(e) => {
                          if (e.key === 'Enter' || e.key === ' ') {
                            e.preventDefault()
                            setCollapsedDates((prev) => {
                              const next = new Set(prev)
                              if (next.has(row.group.id)) next.delete(row.group.id)
                              else next.add(row.group.id)
                              return next
                            })
                          }
                        }}
                        {...stylex.props(styles.groupHeader)}
                      >
                        <LauncherIcon
                          name={row.collapsed ? 'chevronRight' : 'chevronDown'}
                          size="xs"
                        />
                        <span>{t(DATE_GROUP_KEYS[row.group.id])}</span>
                      </div>
                    )
                  }
                  if (row.kind === 'project') {
                    const projectId = row.group.project.id
                    const toggleProjectCollapse = (forceCollapse?: boolean) => {
                        setCollapsedProjects((prev) => {
                          const next = new Set(prev)
                          const shouldCollapse =
                            forceCollapse !== undefined ? forceCollapse : !next.has(projectId)
                          if (shouldCollapse) {
                            next.add(projectId)
                            setExpandedProjectExtra((extra) => {
                              if (!extra.has(projectId)) return extra
                              const copy = new Map(extra)
                              copy.delete(projectId)
                              return copy
                            })
                          } else {
                            next.delete(projectId)
                          }
                          return next
                        })
                      }
                      return (
                      <div
                        role="button"
                        tabIndex={0}
                        onClick={() => toggleProjectCollapse()}
                        onKeyDown={(e) => {
                          if (e.key === 'Enter' || e.key === ' ') {
                            e.preventDefault()
                            toggleProjectCollapse()
                          } else if (e.key === 'ArrowLeft' && !row.collapsed) {
                            e.preventDefault()
                            toggleProjectCollapse(true)
                          } else if (e.key === 'ArrowRight' && row.collapsed) {
                            e.preventDefault()
                            toggleProjectCollapse(false)
                          }
                        }}
                        {...stylex.props(styles.projectHeader)}
                      >
                        <LauncherIcon
                          name={row.collapsed ? 'folder' : 'folderOpen'}
                          size="sm"
                        />
                        <span {...stylex.props(styles.projectHeaderLabel)}>
                          {row.group.displayName}
                        </span>
                        <IconButton
                          icon="plus"
                          size="xs"
                          aria-label={t('sidebar.new_task')}
                          onClick={(e) => {
                            e.stopPropagation()
                            if (row.group.isProjectless && onCreateProjectless) {
                              onCreateProjectless()
                            } else {
                              onNewTask(projectId)
                            }
                          }}
                        />
                      </div>
                    )
                  }
                  if (row.kind === 'showMore') {
                    return (
                      <div {...stylex.props(styles.showMoreRow)}>
                        <span aria-hidden="true" {...stylex.props(styles.treeLine)} />
                        <button
                          type="button"
                          onClick={() => {
                            setExpandedProjectExtra((prev) => {
                              const next = new Map(prev)
                              next.set(row.projectId, (next.get(row.projectId) ?? 0) + 30)
                              return next
                            })
                          }}
                          {...stylex.props(styles.showMoreBtn)}
                        >
                          <LauncherIcon name="cornerDownRight" size="xs" />
                          <span>{t('sidebar.show_more')}</span>
                        </button>
                      </div>
                    )
                  }
                  if (row.kind === 'session') {
                    const { session, projectName } = row.item
                    const isSelected = session.id === selectedSessionId
                    const isRenaming = renamingId === session.id
                    const timeText = sessionTimeLabel(session, nowSeconds, t)
                    if (isRenaming) {
                      return (
                        <div {...stylex.props(styles.renameWrap)}>
                          <TextField
                            ref={renameInputRef}
                            size="compact"
                            value={renameDraft}
                            onChange={(e) => setRenameDraft(e.target.value)}
                            onBlur={() => commitRename(session.id)}
                            onKeyDown={(e) => handleRenameKey(e, session.id)}
                          />
                        </div>
                      )
                    }

                    const contextSections: ActionMenuSection[] = [
                      {
                        items: [
                          {
                            id: 'rename',
                            label: t('actions.rename'),
                            icon: 'pencil',
                            onSelect: () => startRename(session),
                          },
                          {
                            id: 'delete',
                            label: t('actions.remove'),
                            icon: 'trash',
                            destructive: true,
                            onSelect: () => onDeleteSession(session.id),
                          },
                        ],
                      },
                    ]

                    return (
                      <div
                        {...stylex.props(
                          styles.sessionRowWrap,
                          row.indented && styles.sessionIndentedWrap,
                        )}
                      >
                        {row.indented ? (
                          <span aria-hidden="true" {...stylex.props(styles.treeLine)} />
                        ) : null}
                        <ContextMenuSurface sections={contextSections}>
                          <button
                            type="button"
                            onClick={() => onSelectSession(session.id)}
                            {...stylex.props(
                              styles.sessionCard,
                              isSelected && styles.sessionCardSelected,
                            )}
                          >
                            <div {...stylex.props(styles.sessionTop)}>
                              <span
                                {...stylex.props(
                                  styles.sessionTitle,
                                  isSelected && styles.sessionTitleSelected,
                                )}
                              >
                                {displayTitle(session, t('session.new_task'))}
                              </span>
                              {unread.has(session.id) && <span style={{ fontWeight: 600, fontSize: 11 }}>{t('session.unread')}</span>}
                              <SessionStatusIcon status={session.status} />
                            </div>
                            <div {...stylex.props(styles.sessionBottom)}>
                              <span
                                {...stylex.props(styles.sessionDetail)}
                                style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}
                              >
                                {row.indented ? (
                                  <WorkspaceDetail
                                    session={session}
                                    path={projectPaths.get(session.project_id)}
                                    fallback={projectBranches?.[session.project_id]}
                                  />
                                ) : (
                                  <>
                                    <LauncherIcon name="folder" size="xs" />
                                    <span style={{ overflow: 'hidden', textOverflow: 'ellipsis' }}>{projectName}</span>
                                  </>
                                )}
                              </span>
                              {timeText ? (
                                <span {...stylex.props(styles.sessionTime)}>{timeText}</span>
                              ) : null}
                            </div>
                          </button>
                        </ContextMenuSurface>
                      </div>
                    )
                  }
                  return null
                }}
              />
            )}
          </div>
        </>
      )}

      <div {...stylex.props(styles.footer)}>
        {mode !== 'settings' ? (
          <HintTooltip label={t('settings.title')} shortcut="mod+,">
            <IconButton
              icon="settings"
              size="md"
              aria-label={t('settings.title')}
              onClick={() => onOpenSettings('general')}
            />
          </HintTooltip>
        ) : (
          <span />
        )}
        <span
          aria-label={t('daemon.phase_connected')}
          title={t('daemon.phase_connected')}
          {...stylex.props(styles.statusDot)}
        />
      </div>
    </aside>
  )
}

function SidebarNavItem({
  icon,
  label,
  active = false,
  onClick,
}: {
  icon: LauncherIconName
  label: string
  active?: boolean
  onClick: () => void
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      {...stylex.props(styles.navRow, active && styles.navRowActive)}
    >
      <span {...stylex.props(styles.navIconSlot, active && styles.navIconActive)}>
        <LauncherIcon name={icon} size="md" />
      </span>
      <span {...stylex.props(styles.navLabel)}>{label}</span>
    </button>
  )
}

function SessionStatusIcon({ status }: { status: AgentSession['status'] }) {
  if (status === 'working' || status === 'connecting') {
    return <LauncherIcon name="loaderCircle" size="xs" spin xstyle={styles.statusIconAccent} />
  }
  if (status === 'background') {
    return <LauncherIcon name="hourglass" size="xs" xstyle={styles.statusIconSecondary} />
  }
  if (status === 'waiting') {
    return <LauncherIcon name="alert" size="xs" xstyle={styles.statusIconWarning} />
  }
  if (status === 'failed') {
    return <LauncherIcon name="x" size="xs" xstyle={styles.statusIconDanger} />
  }
  return null
}
