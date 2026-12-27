import * as stylex from '@stylexjs/stylex'
import {
  firstSubagentPage,
  hostFileOwner,
  hostReadScope,
  hostParent,
  resolveHostFile,
  isHostImagePath,
  EditorDraftSync,
  supportsEditorDrafts,
  saveHostTextAs,
  supportsHostFiles,
  type FileLocation,
  type HostLink,
  listTerminals,
  subagentHistoryQuery,
  subagentNavigation,
  supportsSubagentHistory,
  type LauncherClient,
  supportsTerminalSessions,
  type ReviewDiffSource,
  type TerminalInfo,
  type TerminalTarget,
} from '@launcher/client'
import { formatWorkingElapsed } from '@launcher/client/transcript-presentation'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { toast } from '@ui-sdk/react/toast'
import {
  lazy,
  Suspense,
  useCallback,
  useEffect,
  useLayoutEffect,
  useEffectEvent,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from 'react'
import { Virtuoso } from 'react-virtuoso'
import { useWorkspaceRepositories } from '@/hooks/use-daemon-data'
import { invalidateGitQueries, useGitOperation, useRegisterEdits, useUnsavedFiles } from '@/hooks/use-git-operation'
import {
  collectWorkspaceDiff,
  daemonKeys,
  discardRepositoryChanges,
  prepareDiscard,
  discardReviewFile,
  fetchRepository,
  pullRepository,
  setReviewFileStaged,
  listWorkspaceTree,
  readWorkspaceTextFile,
  writeWorkspaceTextFile,
} from '@/lib/daemon-api'
import { daemonScopeKey } from '@/lib/connection'
import { useDaemon } from '@/lib/daemon-context'
import { repositoryLabel, reviewDiscardScope, reviewFiles, reviewRepository, syncFailure } from '@/lib/git-review'
import { backgroundStatusKey, useI18n } from '@/lib/i18n'
import { useMacLikePlatform } from '@/lib/platform'
import { reviewDiffSourceLabel } from '@/lib/review-diff'
import {
  liveBackgroundCount,
  showInBackgroundList,
  tabNavigationIndex,
  treeNavigationAction,
  type TabNavigationKey,
  type TreeNavigationKey,
} from '@/lib/right-panel-state'
import { backgroundKeyId, canStopBackgroundWork, isLiveBackgroundStatus, type BackgroundWorkItem } from '@launcher/client'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import type { CodeDiffSurfaceHandle, DiffSurfaceFile } from './code-surfaces'
import { FileTypeIcon, LauncherIcon, type LauncherIconName } from './launcher-icon'
import { MarkdownView, TranscriptLinkContext, WorkspaceImage } from './markdown-view'
import { downloadHostPath } from '@/lib/device-transfer'
import { useHostDialogs } from './host-dialogs'
import { DaemonFilePicker } from './daemon-file-picker'
import { RepositoryBar } from './repository-bar'
import { PanelResizeHandle } from './panel-resize-handle'
import {
  ActionMenu,
  Button,
  IconButton,
  MenuChip,
  PulseDot,
  Segmented,
  TextField,
  type ActionMenuSection,
} from './primitives'

const LazyCodeFileSurface = lazy(() =>
  import('./code-surfaces').then((m) => ({ default: m.CodeFileSurface })),
)
const LazyCodeDiffSurface = lazy(() =>
  import('./code-surfaces').then((m) => ({ default: m.CodeDiffSurface })),
)
const LazyTerminalSurface = lazy(() =>
  import('./terminal-surface').then((m) => ({ default: m.TerminalSurface })),
)

export type RightPanelTab =
  | { id: string; kind: 'files'; selectedPath: string | null; location?: FileLocation; directory?: string }
  | { id: string; kind: 'diff'; source: ReviewDiffSource; repository?: string; workspace?: string; reviewWidth?: number }
  | { id: string; kind: 'terminal'; title: string; target: TerminalTarget }
  | { id: string; kind: 'background'; itemKey: string }
  | { id: string; kind: 'subagentHistory'; sessionId: string }

const styles = stylex.create({
  shell: {
    height: '100%',
    display: 'flex',
    flexDirection: 'column',
    paddingTop: 36,
    paddingRight: 4,
    paddingBottom: 4,
    paddingLeft: 0,
    flexShrink: 0,
    position: 'relative',
  },
  topStrip: {
    position: 'absolute',
    top: 0,
    left: 0,
    right: 4,
    height: 36,
    display: 'flex',
    alignItems: 'center',
    gap: 4,
    paddingInline: 4,
  },
  tabsScroll: {
    flex: 1,
    minWidth: 0,
    display: 'flex',
    alignItems: 'center',
    gap: 3,
    overflowX: 'auto',
  },
  tab: {
    height: 28,
    minWidth: 96,
    maxWidth: 176,
    paddingInline: 8,
    borderRadius: radii.sm,
    display: 'inline-flex',
    alignItems: 'center',
    gap: 6,
    fontSize: fonts.subhead,
    color: {
      default: colors.textSecondary,
      ':hover': colors.text,
    },
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
    },
    cursor: 'pointer',
    flexShrink: 0,
    transitionProperty: 'background-color, color',
    transitionDuration: '120ms',
    outline: {
      default: 'none',
      ':focus-visible': `2px solid ${colors.inputBorderFocus}`,
    },
    outlineOffset: -2,
  },
  tabActive: {
    backgroundColor: colors.overlayStrong,
    color: colors.text,
    fontWeight: 500,
  },
  tabTitle: {
    flex: 1,
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
    textAlign: 'left',
  },
  dirtyDot: {
    width: 6,
    height: 6,
    borderRadius: radii.full,
    backgroundColor: colors.warning,
    flexShrink: 0,
  },
  card: {
    flex: 1,
    minHeight: 0,
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.surface,
    display: 'flex',
    flexDirection: 'column',
    overflow: 'hidden',
  },
  chooserWrap: {
    flex: 1,
    minHeight: 0,
    overflowY: 'auto',
    display: 'flex',
    flexDirection: 'column',
    alignItems: 'center',
    gap: 12,
    padding: 16,
  },
  quickActions: {
    display: 'flex',
    flexWrap: 'wrap',
    width: 'min(420px, 100%)',
    gap: 6,
  },
  checkoutLabel: {
    width: '100%',
    overflowWrap: 'anywhere',
    fontSize: fonts.subhead,
    color: colors.textSecondary,
  },
  chooserGrid: {
    width: 'min(420px, 100%)',
    display: 'grid',
    gridTemplateColumns: 'repeat(2, minmax(0, 1fr))',
    gap: 10,
  },
  chooserCard: {
    height: 116,
    padding: 14,
    borderRadius: radii.md,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: {
      default: colors.border,
      ':hover': colors.borderStrong,
    },
    backgroundColor: {
      default: colors.raised,
      ':hover': colors.overlay,
    },
    display: 'flex',
    flexDirection: 'column',
    alignItems: 'flex-start',
    justifyContent: 'space-between',
    cursor: 'pointer',
    textAlign: 'left',
    transitionProperty: 'background-color, border-color, transform',
    transitionDuration: '130ms',
    transform: {
      default: 'scale(1)',
      ':active': 'scale(0.985)',
    },
    outline: {
      default: 'none',
      ':focus-visible': `2px solid ${colors.inputBorderFocus}`,
    },
    outlineOffset: -2,
  },
  chooserTitle: {
    fontSize: fonts.body,
    fontWeight: 600,
    color: colors.text,
  },
  chooserDesc: {
    fontSize: fonts.caption,
    color: colors.textTertiary,
  },
  subHeader: {
    minHeight: 36,
    minWidth: 0,
    paddingBlock: 5,
    flexWrap: 'wrap',
    overflowWrap: 'anywhere',
    paddingInline: 10,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 8,
    flexShrink: 0,
  },
  fileActions: {
    display: 'flex',
    flexWrap: 'wrap',
    alignItems: 'center',
    gap: 4,
    maxWidth: '100%',
    minWidth: 0,
  },
  splitBody: {
    flex: 1,
    minHeight: 0,
    display: 'flex',
    overflow: 'hidden',
  },
  mainPane: {
    flex: 1,
    minWidth: 0,
    minHeight: 0,
    display: 'flex',
    flexDirection: 'column',
    overflow: 'hidden',
    position: 'relative',
  },
  treePane: {
    flexShrink: 0,
    borderLeftWidth: 1,
    borderLeftStyle: 'solid',
    borderLeftColor: colors.border,
    backgroundColor: colors.inset,
    display: 'flex',
    flexDirection: 'column',
    minHeight: 0,
  },
  treeRow: {
    height: 26,
    paddingRight: 8,
    display: 'flex',
    alignItems: 'center',
    gap: 6,
    fontSize: fonts.subhead,
    color: colors.textSecondary,
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
    },
    cursor: 'pointer',
    width: '100%',
    textAlign: 'left',
    transitionProperty: 'background-color, color',
    transitionDuration: '100ms',
    outline: {
      default: 'none',
      ':focus-visible': `2px solid ${colors.inputBorderFocus}`,
    },
    outlineOffset: -2,
  },
  treeRowSelected: {
    backgroundColor: colors.overlayStrong,
    color: colors.text,
  },
  treeName: {
    flex: 1,
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  findReplaceBar: {
    padding: 8,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
    backgroundColor: colors.raised,
    display: 'flex',
    flexDirection: 'column',
    gap: 6,
    flexShrink: 0,
  },
  findRow: {
    display: 'flex',
    flexWrap: 'wrap',
    alignItems: 'center',
    gap: 4,
  },
  mdPreviewWrap: {
    flex: 1,
    minHeight: 0,
    overflowY: 'auto',
    padding: 20,
  },
  historyRow: {
    width: '100%',
    padding: 10,
    borderRadius: radii.md,
    display: 'flex',
    flexDirection: 'column',
    alignItems: 'flex-start',
    gap: 4,
    cursor: 'pointer',
    textAlign: 'left',
    color: colors.text,
    fontSize: fonts.subhead,
    backgroundColor: { default: colors.inset, ':hover': colors.overlay },
    outline: { default: 'none', ':focus-visible': `2px solid ${colors.inputBorderFocus}` },
  },
  refreshHistory: { marginLeft: 'auto' },
  historyControls: {
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    flexWrap: 'wrap',
    gap: 6,
    color: colors.textSecondary,
    fontSize: fonts.subhead,
  },
  workOverview: {
    width: 'min(420px, 100%)',
    flexShrink: 0,
  },
  agentHeader: {
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 6,
  },
  workGroup: {
    display: 'flex',
    alignItems: 'center',
    gap: 6,
    height: 30,
    margin: 0,
    paddingInline: 9,
  },
  workRow: {
    display: 'flex',
    alignItems: 'center',
    gap: 6,
    paddingBlock: 2,
  },
  workButton: {
    flex: 1,
    minWidth: 0,
    height: 28,
  },
  workHeading: {
    fontSize: fonts.subhead,
    color: colors.textSecondary,
    fontWeight: 600,
    paddingBlock: 6,
  },
  disclosure: {
    cursor: 'pointer',
    outline: { default: 'none', ':focus-visible': `2px solid ${colors.inputBorderFocus}` },
  },
  bgBody: {
    flex: 1,
    minHeight: 0,
    display: 'flex',
    flexDirection: 'column',
    padding: 14,
    gap: 10,
    overflowY: 'auto',
    overflowWrap: 'anywhere',
  },
  bgLog: {
    flex: 1,
    minHeight: 140,
    margin: 0,
    padding: 10,
    borderRadius: radii.md,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.inset,
    fontFamily: fonts.mono,
    fontSize: fonts.code,
    lineHeight: 1.5,
    color: colors.textSecondary,
    overflow: 'auto',
    whiteSpace: 'pre-wrap',
    wordBreak: 'break-word',
  },
  flex1: {
    flex: 1,
  },
  emptyCenter: {
    flex: 1,
    display: 'grid',
    placeItems: 'center',
    fontSize: fonts.subhead,
    color: colors.textTertiary,
    padding: 20,
  },
})

function stripAnsi(text: string): string {
  // eslint-disable-next-line no-control-regex
  return text.replace(/\u001b\[[0-9;?]*[ -/]*[@-~]/g, '')
}

interface FileEdit {
  owner: string
  cwd: string
  version: string
  content: string
  revision: number
  save?: 'saving' | 'unconfirmed'
  draft?: EditorDraftSync
}

type SavedFileEdit = { edit: FileEdit; version: string | null }

export interface RightPanelProps {
  width: number
  cwd: string
  active?: boolean
  canReview: boolean
  tabs: RightPanelTab[]
  activeTabId: string | null
  backgroundWork: BackgroundWorkItem[]
  onSelectTab: (id: string) => void
  onCloseTab: (id: string) => void
  onAddTab: (kind: 'files' | 'diff' | 'terminal' | 'background', terminal?: TerminalInfo) => void
  openTerminalIds?: ReadonlySet<string>
  onUpdateTab: (id: string, patch: Partial<RightPanelTab>) => void
  workspaceGit?: { root: string; branch: string | null; commit: () => void; compare: () => void }
  onPublish: (root: string, pushOnly: boolean) => void
  onHostLink?: (target: HostLink) => void
  onOpenFile?: (path: string, currentDirty: boolean) => void
  onStopBackgroundWork: (item: BackgroundWorkItem) => Promise<void>
  onOpenBackgroundWork?: (item: BackgroundWorkItem) => void
  onOpenSubagentHistory?: () => void
  onClosePanel: () => void
}

export function RightPanel({
  width,
  cwd,
  active = true,
  canReview,
  tabs: allTabs,
  activeTabId,
  backgroundWork,
  onSelectTab,
  onCloseTab,
  onAddTab,
  openTerminalIds,
  onUpdateTab,
  workspaceGit,
  onPublish,
  onHostLink,
  onOpenFile,
  onStopBackgroundWork,
  onOpenBackgroundWork,
  onOpenSubagentHistory,
  onClosePanel,
}: RightPanelProps) {
  const { t } = useI18n()
  // Opening Git review unmounts the editor. Keep only modified buffers, not
  // hidden editor instances, and never let Pull discard those buffers.
  const [edits, setEdits] = useState<Map<string, FileEdit>>(() => new Map())
  const { client, config, connectionCount, phase } = useDaemon()
  const [adding, setAdding] = useState(false)
  const sessions = useQuery({
    queryKey: ['daemon', daemonScopeKey(config), 'terminal-list', cwd, connectionCount],
    enabled: adding && active && !!client && supportsTerminalSessions(client),
    queryFn: () => listTerminals(client!, cwd),
    retry: false,
    staleTime: 0,
  })
  useRegisterEdits(client, edits)
  const tabRefs = useRef<Map<string, HTMLDivElement>>(new Map())
  const tabs = useMemo(
    () => canReview ? allTabs : allTabs.filter((tab) => tab.kind !== 'diff'),
    [allTabs, canReview],
  )
  const activeTab = tabs.find((tab) => tab.id === activeTabId) ?? tabs[0] ?? null

  useLayoutEffect(() => {
    if (!active || !activeTab?.id) return
    tabRefs.current.get(activeTab.id)?.scrollIntoView?.({ block: 'nearest', inline: 'nearest' })
  }, [active, activeTab?.id, width])

  const updateEdit = useCallback((path: string, edit: FileEdit | null, saved?: SavedFileEdit) => {
    setEdits((prev) => {
      const current = prev.get(path)
      if (!edit && !current) return prev
      if (saved && (saved.edit.owner !== current?.owner || saved.edit.cwd !== current.cwd || saved.edit.version !== current.version)) return prev
      const next = new Map(prev)
      if (saved && current && saved.version === null) {
        // Losing the reply can leave the disk at either version. Keep the
        // buffer, even if the user undid to the old text while saving.
        next.set(path, { ...current, save: 'unconfirmed' })
      } else if (saved?.version && current && current.content !== saved.edit.content) {
        // The user continued typing while the daemon was saving.
        next.set(path, { ...current, version: saved.version, save: undefined })
      } else if (edit) {
        next.set(path, edit)
      } else {
        next.delete(path)
      }
      return next
    })
  }, [])

  const { askConfirm, dialogs } = useHostDialogs(JSON.stringify([active, cwd, activeTabId, ...hostReadScope(client)]))
  const currentEdits = useRef(edits)
  useLayoutEffect(() => { currentEdits.current = edits }, [edits])

  async function handleTabClose(tab: RightPanelTab) {
    if (tab.kind === 'files' && tab.selectedPath && edits.has(tab.selectedPath)) {
      if (edits.get(tab.selectedPath)?.save === 'saving') {
        toast.error(t('common.saving'))
        return
      }
      const edit = edits.get(tab.selectedPath)
      if (!await askConfirm(t('files.discard_unsaved')) || currentEdits.current.get(tab.selectedPath) !== edit) return
      void edit?.draft?.discardLocal()
      updateEdit(tab.selectedPath, null)
    }
    onCloseTab(tab.id)
  }

  const hasWork = activeTab && onOpenBackgroundWork
    && backgroundWork.some((entry) => showInBackgroundList(entry, Boolean(onOpenSubagentHistory)))
  const liveCount = liveBackgroundCount(backgroundWork)
  // Review already has a repository picker and repository-scoped controls.
  const checkout = canReview && activeTab?.kind !== 'diff' ? workspaceGit : undefined
  const checkoutLabel = checkout
    ? [repositoryLabel(cwd, checkout.root), checkout.branch].filter(Boolean).join(' · ')
    : ''
  const gitActions = checkout ? [
    { id: 'commit', icon: 'gitCommitHorizontal', label: t('environment.commit_or_push'), onSelect: checkout.commit },
    { id: 'branch', icon: 'gitBranch', label: t('environment.compare_branch'), onSelect: checkout.compare },
  ] as const : []
  const addMenuSections: ActionMenuSection[] = [
    {
      items: [
        { id: 'files', label: t('right_panel.files'), icon: 'file', onSelect: () => onAddTab('files') },
        ...(canReview ? [{
          id: 'diff', label: t('right_panel.diff'), icon: 'fileDiff' as const, onSelect: () => onAddTab('diff'),
        }] : []),
        {
          id: 'terminal',
          label: t('right_panel.terminal'),
          icon: 'terminal',
          onSelect: () => onAddTab('terminal'),
        },
        ...(hasWork ? [{
          id: 'background',
          label: t('right_panel.background'),
          suffix: liveCount ? String(liveCount) : undefined,
          icon: 'terminalSquare' as const,
          onSelect: () => onAddTab('background'),
        }] : []),
        ...(activeTab && onOpenSubagentHistory ? [{
          id: 'subagentHistory',
          label: t('background.history'),
          icon: 'bot' as const,
          onSelect: onOpenSubagentHistory,
        }] : []),
      ],
    },
  ]

  if (activeTab && checkout) addMenuSections.push({ label: checkoutLabel, items: [...gitActions] })

  if (adding && client && supportsTerminalSessions(client)) {
    const available = (sessions.data ?? []).filter((shell) => !openTerminalIds?.has(shell.terminalId))
    addMenuSections.push({
      label: t('web.terminal_sessions'),
      items: sessions.isFetching || sessions.isError
        ? [{
            id: 'terminal-list',
            label: sessions.isError ? t('common.retry') : t('common.loading'),
            disabled: sessions.isFetching,
            onSelect: () => { void sessions.refetch() },
          }]
        : available.map((shell) => ({
            id: shell.terminalId,
            icon: 'terminal',
            label: `${t('right_panel.terminal')} · ${shell.terminalId.slice(0, 8)}`,
            description: `${shell.cols}×${shell.rows} · ${t(shell.exited ? 'terminal.process_exited'
              : shell.hasWriter ? 'web.terminal_read_only' : 'web.terminal_resume')}`,
            onSelect: () => onAddTab('terminal', shell),
          })),
    })
  }

  return (
    <section {...stylex.props(styles.shell)} style={{ width }} aria-label="Workspace inspector">
      {dialogs}
      <div {...stylex.props(styles.topStrip)}>
        <div {...stylex.props(styles.tabsScroll)} role="tablist">
          {tabs.map((tab, tabIdx) => {
            const isTabActive = tab.id === activeTab?.id
            const bgItem =
              tab.kind === 'background'
                ? backgroundWork.find((item) => backgroundKeyId(item.key) === tab.itemKey)
                : null
            const icon: LauncherIconName =
              tab.kind === 'subagentHistory'
                ? 'bot'
                : tab.kind === 'files'
                  ? 'file'
                  : tab.kind === 'diff'
                    ? 'fileDiff'
                    : tab.kind === 'terminal'
                      ? 'terminal'
                      : bgItem?.key.kind === 'subagent'
                        ? 'sparkle'
                        : 'terminalSquare'
            const label =
              tab.kind === 'subagentHistory'
                ? t('background.history')
                : tab.kind === 'files'
                  ? tab.selectedPath?.split('/').at(-1) ?? t('right_panel.files')
                  : tab.kind === 'diff'
                    ? reviewDiffSourceLabel(tab.source, t)
                    : tab.kind === 'terminal'
                      ? tab.title || t('right_panel.terminal')
                      : bgItem?.title || t('right_panel.background')
            const isDirty =
              tab.kind === 'files' && Boolean(tab.selectedPath && edits.has(tab.selectedPath))
            return (
              <div
                key={tab.id}
                ref={(node) => {
                  if (node) tabRefs.current.set(tab.id, node)
                  else tabRefs.current.delete(tab.id)
                }}
                role="tab"
                aria-selected={isTabActive}
                tabIndex={isTabActive ? 0 : -1}
                onClick={() => onSelectTab(tab.id)}
                onKeyDown={(e) => {
                  if (e.metaKey || e.ctrlKey || e.altKey) return
                  if (e.key === 'Enter' || e.key === ' ') {
                    e.preventDefault()
                    onSelectTab(tab.id)
                    return
                  }
                  if (
                    e.key === 'ArrowLeft' ||
                    e.key === 'ArrowRight' ||
                    e.key === 'Home' ||
                    e.key === 'End'
                  ) {
                    e.preventDefault()
                    const nextIdx = tabNavigationIndex(tabs.length, tabIdx, e.key as TabNavigationKey)
                    const nextTab = tabs[nextIdx]
                    if (nextTab) {
                      onSelectTab(nextTab.id)
                      tabRefs.current.get(nextTab.id)?.focus()
                    }
                  }
                }}
                {...stylex.props(styles.tab, isTabActive && styles.tabActive)}
              >
                {tab.kind === 'files' && tab.selectedPath ? (
                  <FileTypeIcon path={tab.selectedPath} size="xs" />
                ) : (
                  <LauncherIcon name={icon} size="xs" />
                )}
                <span {...stylex.props(styles.tabTitle)}>{label}</span>
                {isDirty ? <span aria-label="Unsaved" {...stylex.props(styles.dirtyDot)} /> : null}
                <IconButton
                  icon="x"
                  size="xs"
                  aria-label={tab.kind === 'terminal' && client && supportsTerminalSessions(client)
                    ? `${t('web.terminal_detach')} · ${label}` : t('right_panel.close_tab', { title: label })}
                  onClick={(e) => {
                    e.stopPropagation()
                    void handleTabClose(tab)
                  }}
                />
              </div>
            )
          })}
        </div>

        <ActionMenu
          align="end"
          sections={addMenuSections}
          onOpenChange={setAdding}
          trigger={<IconButton icon="plus" size="md" aria-label={t('right_panel.new_tab')} />}
        />
        <IconButton
          icon="panelRight"
          size="md"
          aria-label={t('shortcuts.toggle_right_panel')}
          onClick={onClosePanel}
        />
      </div>

      <div {...stylex.props(styles.card)}>
        {!activeTab ? (
          <div {...stylex.props(styles.chooserWrap)}>
            <div {...stylex.props(styles.quickActions)}>
              <strong {...stylex.props(styles.workHeading)}>{t('right_panel.overview')}</strong>
            </div>
            <div {...stylex.props(styles.chooserGrid)}>
              <ChooserCard
                icon="file"
                title={t('right_panel.files')}
                desc={t('right_panel.files_desc')}
                onClick={() => onAddTab('files')}
              />
              {canReview ? (
                <ChooserCard
                  icon="fileDiff"
                  title={t('right_panel.diff')}
                  desc={t('right_panel.diff_desc')}
                  onClick={() => onAddTab('diff')}
                />
              ) : null}
              <ChooserCard
                icon="terminal"
                title={t('right_panel.terminal')}
                desc={t('right_panel.terminal_desc')}
                onClick={() => onAddTab('terminal')}
              />
            </div>
            {checkout ? (
              <div role="group" aria-label={checkoutLabel} {...stylex.props(styles.quickActions)}>
                <strong title={checkout.root} {...stylex.props(styles.checkoutLabel)}>{checkoutLabel}</strong>
                {gitActions.map((action) => (
                  <Button key={action.id} size="sm" onClick={action.onSelect}>
                    <LauncherIcon name={action.icon} size="xs" />
                    {action.label}
                  </Button>
                ))}
              </div>
            ) : null}
            {onOpenBackgroundWork ? (
              <div {...stylex.props(styles.workOverview)}>
                <BackgroundGroups
                  items={backgroundWork}
                  onOpenHistory={onOpenSubagentHistory}
                  onOpenItem={onOpenBackgroundWork}
                  onStop={onStopBackgroundWork}
                />
              </div>
            ) : null}
          </div>
        ) : activeTab.kind === 'files' ? (
          <FilesSurface
            panelWidth={width}
            key={JSON.stringify([cwd, activeTab.id])}
            cwd={cwd}
            active={active}
            selectedPath={activeTab.selectedPath}
            location={activeTab.location}
            directory={activeTab.directory}
            onHostLink={onHostLink}
            onSelectPath={(path, currentDirty) => {
              if (onOpenFile) {
                onOpenFile(path, currentDirty)
              } else {
                onUpdateTab(activeTab.id, { selectedPath: path })
              }
            }}
            localEdit={activeTab.selectedPath ? edits.get(activeTab.selectedPath) : undefined}
            updateEdit={updateEdit}
          />
        ) : activeTab.kind === 'diff' ? (
          <DiffSurface
            panelWidth={width}
            key={JSON.stringify([cwd, activeTab.id])}
            active={active}
            cwd={cwd}
            source={activeTab.source}
            workspaceRoot={workspaceGit?.root}
            selected={activeTab.workspace === cwd ? activeTab.repository : undefined}
            onTargetChange={(source, repository) => onUpdateTab(activeTab.id, { source, repository, workspace: cwd })}
            onPublish={onPublish}
          />
        ) : activeTab.kind === 'subagentHistory' && active ? (
          phase === 'connected' && client && supportsSubagentHistory(client) ? (
            <SubagentHistory
              key={JSON.stringify([activeTab.sessionId, daemonScopeKey(config), connectionCount])}
              client={client}
              sessionId={activeTab.sessionId}
              backgroundWork={backgroundWork}
              scope={[daemonScopeKey(config), connectionCount]}
            />
          ) : (
            <div role="status" {...stylex.props(styles.emptyCenter)}>
              {t(phase === 'connected' ? 'background.history_unsupported' : 'web.daemon_connection_closed')}
            </div>
          )
        ) : activeTab.kind === 'background' ? (
          <BackgroundSurface
            onOpenHistory={onOpenSubagentHistory}
            items={backgroundWork}
            selectedKey={activeTab.itemKey}
            onSelectItem={(itemKey) => {
              const existing = tabs.find((tab) => tab.kind === 'background' && tab.itemKey === itemKey)
              if (existing) {
                onSelectTab(existing.id)
                tabRefs.current.get(existing.id)?.focus()
              } else {
                onUpdateTab(activeTab.id, { itemKey })
              }
            }}
            onStop={onStopBackgroundWork}
          />
        ) : null}

        {/* Keep open terminal tabs mounted so switching tabs never kills running PTY shells. */}
        {tabs
          .filter((tab): tab is Extract<RightPanelTab, { kind: 'terminal' }> => tab.kind === 'terminal')
          .map((tab) => {
            const isTerminalVisible = active && activeTab?.id === tab.id
            return (
              <div
                key={tab.id}
                style={{
                  display: activeTab?.id === tab.id ? 'flex' : 'none',
                  flex: 1,
                  minHeight: 0,
                  width: '100%',
                  height: '100%',
                }}
              >
                <Suspense fallback={<div {...stylex.props(styles.emptyCenter)}>{t('terminal.starting')}</div>}>
                  <LazyTerminalSurface
                    client={client}
                    target={tab.target}
                    onHostLink={onHostLink}
                    visible={isTerminalVisible}
                    onTitleChange={(title) => onUpdateTab(tab.id, { title })}
                  />
                </Suspense>
              </div>
            )
          })}
      </div>
    </section>
  )
}

function ChooserCard({
  icon,
  title,
  desc,
  onClick,
}: {
  icon: LauncherIconName
  title: string
  desc: string
  onClick: () => void
}) {
  return (
    <button type="button" onClick={onClick} {...stylex.props(styles.chooserCard)}>
      <LauncherIcon name={icon} size="lg" />
      <div>
        <div {...stylex.props(styles.chooserTitle)}>{title}</div>
        <div {...stylex.props(styles.chooserDesc)}>{desc}</div>
      </div>
    </button>
  )
}

const MD_MODE_STORAGE_KEY = 'launcher.files.md-mode'

function readStoredMdMode(): 'source' | 'preview' {
  try {
    return window.localStorage.getItem(MD_MODE_STORAGE_KEY) === 'preview' ? 'preview' : 'source'
  } catch {
    return 'source'
  }
}

function compileSearchRegexWithError(
  findQuery: string,
  matchCase: boolean,
  wholeWord: boolean,
  useRegex: boolean,
): { regex: RegExp | null; invalid: boolean } {
  if (!findQuery) return { regex: null, invalid: false }
  try {
    let pattern = useRegex ? findQuery : findQuery.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
    if (wholeWord) pattern = `\\b${pattern}\\b`
    return { regex: new RegExp(pattern, matchCase ? 'g' : 'gi'), invalid: false }
  } catch {
    return { regex: null, invalid: true }
  }
}

// A 280px inspector cannot fit an editor beside a 184px tree. Preserve the
// requested width for later expansion, and keep both panes accessible now.
function treeLayout(panelWidth: number, requested: number, limit: number) {
  const maxTreeWidth = Math.min(limit, panelWidth - 260)
  return { stacked: maxTreeWidth < 140, treeWidth: Math.min(requested, Math.max(140, maxTreeWidth)), maxTreeWidth }
}

function FilesSurface({
  panelWidth,
  cwd,
  active,
  selectedPath,
  location,
  directory,
  onHostLink,
  onSelectPath,
  localEdit,
  updateEdit,
}: {
  panelWidth: number
  cwd: string
  active: boolean
  selectedPath: string | null
  location?: FileLocation
  directory?: string
  onHostLink?: (target: HostLink) => void
  onSelectPath: (path: string, currentDirty: boolean) => void
  localEdit?: FileEdit
  updateEdit: (path: string, edit: FileEdit | null, saved?: SavedFileEdit) => void
}) {
  const { t } = useI18n()
  const isMac = useMacLikePlatform()
  const primaryShortcut = (mac: string, other: string) => (isMac ? mac : other)
  const { client, config } = useDaemon()
  const queryClient = useQueryClient()
  const [expanded, setExpanded] = useState<string[]>([])
  const [pickerState, setPickerState] = useState({ directory, open: Boolean(directory) })
  const picker = pickerState.open
  const setPicker = (open: boolean) => setPickerState({ directory, open })
  if (directory !== pickerState.directory) setPicker(Boolean(directory))
  const [copying, setCopying] = useState(false)
  const { askPath, askConfirm, dialogs } = useHostDialogs(JSON.stringify([active, selectedPath, ...hostReadScope(client)]))
  const [requestedWidth, setTreeWidth] = useState(184)
  const { stacked, treeWidth, maxTreeWidth } = treeLayout(panelWidth, requestedWidth, 360)
  const [treeFocusIndex, setTreeFocusIndex] = useState(0)
  const treeRowRefs = useRef<Map<number, HTMLButtonElement>>(new Map())
  // The file tab can unmount while a write is in flight.
  const saving = localEdit?.save === 'saving'
  const [markdown, setMarkdown] = useState(() => ({
    location, mode: location ? 'source' as const : readStoredMdMode(),
  }))
  const mdMode = markdown.mode
  if (location !== markdown.location) setMarkdown({ location, mode: location ? 'source' : mdMode })
  const [findOpen, setFindOpen] = useState(false)
  const [findQuery, setFindQuery] = useState('')
  const [replaceText, setReplaceText] = useState('')
  const [matchCase, setMatchCase] = useState(false)
  const [wholeWord, setWholeWord] = useState(false)
  const [useRegex, setUseRegex] = useState(false)
  const [activeMatchIdx, setActiveMatchIdx] = useState(0)

  const setMdMode = useCallback((mode: 'source' | 'preview') => {
    setMarkdown({ location, mode })
    try {
      window.localStorage.setItem(MD_MODE_STORAGE_KEY, mode)
    } catch {
      // ignore
    }
  }, [location])

  const owner = hostFileOwner(client)
  const scope = hostReadScope(client)
  const scopeKey = daemonScopeKey(config)
  const treeQuery = useQuery({
    queryKey: [...daemonKeys.workspaceTree(scopeKey, cwd, expanded), ...scope],
    queryFn: () => listWorkspaceTree(client!, cwd, expanded),
    enabled: Boolean(active && client && config && cwd),
  })

  const moved = Boolean(localEdit && (localEdit.cwd !== cwd || localEdit.owner !== owner))
  const raster = !localEdit && isHostImagePath(selectedPath)
  const fileQuery = useQuery({
    queryKey: [...daemonKeys.workspaceFile(
      scopeKey,
      cwd,
      selectedPath ?? '',
    ), ...scope],
    queryFn: () => readWorkspaceTextFile(client!, cwd, selectedPath!),
    enabled: Boolean(active && client && config && cwd && selectedPath && !moved && !raster),
    retry: false,
  })

  const savedContent = fileQuery.data?.content ?? ''
  const savedVersion = fileQuery.data?.version
  const readOnly = Boolean(fileQuery.data && (!savedVersion ||
    !client?.daemonInfo?.capabilities.includes('versionedFiles')))
  const content = localEdit?.content ?? savedContent
  const revision = localEdit?.revision ?? fileQuery.dataUpdatedAt
  const dirty = Boolean(localEdit && (localEdit.save || moved || content !== savedContent))
  const changedOnDisk = Boolean(localEdit && (moved || fileQuery.isError || (dirty && localEdit.version !== savedVersion)))
  const storedDraft = localEdit?.draft
  const draftClient = savedVersion && !readOnly && !moved && !raster && supportsEditorDrafts(client) ? client : null
  const draftGeneration = draftClient?.generation
  const draft = useMemo(() => {
    if (!selectedPath || !draftClient) return
    if (storedDraft?.client === draftClient && storedDraft.generation === draftGeneration && storedDraft.owner === owner) return storedDraft
    return new EditorDraftSync(draftClient, cwd, selectedPath)
  }, [draftClient, draftGeneration, storedDraft, owner, cwd, selectedPath])
  // Bind the latest edit when a new connection takes over. Typing must not
  // retrigger effect cleanup and flush the debounced writer on every key.
  const resumeEdit = useEffectEvent((writer: EditorDraftSync) => {
    if (localEdit && localEdit.draft !== writer) {
      writer.schedule(localEdit.content, localEdit.version)
      updateEdit(writer.path, { ...localEdit, draft: writer })
    }
  })
  useEffect(() => {
    if (!draft || !active) return
    resumeEdit(draft)
    draft.start()
    return () => { void draft.flush() }
  }, [draft, active])
  const draftState = useSyncExternalStore(
    draft?.subscribe ?? (() => () => {}), draft?.getSnapshot ?? (() => undefined),
  )

  function editContent(next: string, nextRevision: number) {
    if (!selectedPath || moved || readOnly || !savedVersion) return
    // Undo to the old disk text during a save is still an unsaved change
    // once the in-flight replacement succeeds.
    if (!localEdit?.save && next === savedContent) {
      draft?.schedule(null, savedVersion)
      updateEdit(selectedPath, null)
      return
    }
    const version = dirty && localEdit ? localEdit.version : savedVersion
    draft?.schedule(next, version)
    updateEdit(selectedPath, {
      owner,
      cwd,
      version,
      draft,
      content: next,
      revision: nextRevision,
      save: localEdit?.save,
    })
  }

  const isMarkdown = Boolean(selectedPath && /\.(md|mdx|markdown)$/i.test(selectedPath))

  const target = useRef({ client, selectedPath, active, revision })
  useLayoutEffect(() => {
    target.current = { client, selectedPath, active, revision }
  }, [client, selectedPath, active, revision])

  async function saveCopy() {
    if (!selectedPath || !client || !config || copying || saving || moved) return
    const origin = target.current
    const generation = client.generation
    const current = () => origin === target.current && client.connected && client.generation === generation
    setCopying(true)
    try {
      const next = await askPath(t('files.copy_path'), selectedPath)
      if (!next?.trim() || !current()) return
      if (next === selectedPath) return toast.error(t('files.copy_path'))
      const version = await saveHostTextAs(client, cwd, next, content, async () =>
        current() && await askConfirm(t('files.confirm_replace', { path: next })) && current())
      if (!version) return
      await queryClient.invalidateQueries({ queryKey: daemonKeys.workspaceFile(scopeKey, cwd, next) })
      void queryClient.invalidateQueries({ queryKey: ['daemon', scopeKey, 'workspace-tree', cwd] })
      void invalidateGitQueries(queryClient, scopeKey, cwd)
      toast.success(t('files.copy_saved'))
    } catch (error) {
      toast.error(error instanceof Error ? error.message : String(error))
    } finally {
      setCopying(false)
    }
  }

  const saveFile = useCallback(async () => {
    if (!client || !config || !selectedPath || !localEdit || !dirty || saving || changedOnDisk || readOnly || fileQuery.isError) return
    const generation = client.generation
    updateEdit(selectedPath, { ...localEdit, save: 'saving' })
    const queryKey = [...daemonKeys.workspaceFile(scopeKey, cwd, selectedPath), ...hostReadScope(client)]
    try {
      const version = await writeWorkspaceTextFile(client, cwd, selectedPath, content, localEdit.version)
      // A focus refresh may still be returning the pre-save bytes.
      await queryClient.cancelQueries({ queryKey, exact: true })
      if (!client.connected || generation !== client.generation || owner !== hostFileOwner(client)) throw new Error('The host connection changed.')
      queryClient.setQueryData(queryKey, { content, version })
      void draft?.saved(content, version)
      updateEdit(selectedPath, null, { edit: localEdit, version })
      void invalidateGitQueries(queryClient, scopeKey, cwd)
      toast.success(t('files.saved'))
    } catch (cause) {
      updateEdit(selectedPath, null, { edit: localEdit, version: null })
      void queryClient.invalidateQueries({ queryKey, exact: true })
      toast.error(cause instanceof Error ? cause.message : String(cause))
    }
  }, [client, config, owner, cwd, selectedPath, content, dirty, saving, changedOnDisk, readOnly, fileQuery.isError, queryClient, updateEdit, localEdit, draft, t])

  useEffect(() => {
    if (!active) return
    const onKey = (event: KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 's') {
        if (dirty) {
          event.preventDefault()
          if (!copying && !dialogs && !picker && !document.querySelector('[role="dialog"]')) void saveFile()
        }
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [active, dirty, copying, dialogs, picker, saveFile])

  const { regex: searchRegex, invalid: invalidRegex } = useMemo(
    () => compileSearchRegexWithError(findQuery, matchCase, wholeWord, useRegex),
    [findQuery, matchCase, wholeWord, useRegex],
  )

  const matches = useMemo(() => {
    if (!searchRegex) return []
    const out: Array<{ start: number; end: number }> = []
    for (const match of content.matchAll(searchRegex)) {
      if (match.index === undefined) continue
      out.push({ start: match.index, end: match.index + match[0].length })
      if (match[0].length === 0) break
    }
    return out
  }, [content, searchRegex])

  const clampedMatchIdx = matches.length > 0 ? activeMatchIdx % matches.length : 0

  function replaceCurrent() {
    if (!searchRegex || !selectedPath || matches.length === 0) return
    const target = matches[clampedMatchIdx]
    if (!target) return
    const slice = content.slice(target.start, target.end)
    const replaced = useRegex
      ? slice.replace(new RegExp(searchRegex.source, matchCase ? '' : 'i'), replaceText)
      : replaceText
    const next = `${content.slice(0, target.start)}${replaced}${content.slice(target.end)}`
    if (next !== content) {
      editContent(next, revision + 1)
    }
  }

  function replaceAll() {
    if (!searchRegex || !selectedPath) return
    const next = useRegex
      ? content.replace(searchRegex, replaceText)
      : content.replace(searchRegex, () => replaceText)
    if (next !== content) {
      editContent(next, revision + 1)
    }
  }

  const treeEntries = treeQuery.data ?? []
  const toggleDir = useCallback((absolutePath: string) => {
    setExpanded((prev) =>
      prev.includes(absolutePath)
        ? prev.filter((p) => p !== absolutePath)
        : [...prev, absolutePath],
    )
  }, [])

  // Hidden sessions retain edits and save state, without rendering a code
  // surface or issuing a focus refresh for each background session.
  if (!active) return null

  return (
    <>
      {dialogs}
      <div {...stylex.props(styles.subHeader)}>
        <span
          title={selectedPath ?? cwd}
          style={{
            minWidth: 0,
            flex: '1 1 90px',
            fontSize: 12,
            fontFamily: 'var(--launcher-mono)',
            overflow: 'hidden',
            textOverflow: 'ellipsis',
            whiteSpace: 'nowrap',
          }}
        >
          {selectedPath ?? cwd}
        </span>
        <div {...stylex.props(styles.fileActions)}>
          {supportsHostFiles(client) && onHostLink ? (
            <>
              <IconButton size="sm" icon="folderOpen" aria-label={t('file_picker.show_files')} onClick={() => setPicker(true)} />
              <DaemonFilePicker open={picker} onOpenChange={setPicker} mode="file" workspacePath={directory ?? cwd}
                onSelect={(path) => onHostLink({ kind: 'file', path })} />
            </>
          ) : null}
          {selectedPath && client && supportsHostFiles(client) && !moved ? (
            <>
              <IconButton size="sm" icon="download" aria-label={t('files.download_host')} onClick={() => {
                void resolveHostFile(client, cwd, { kind: 'file', path: selectedPath })
                  .then((file) => downloadHostPath(client, file.path))
                  .catch((cause) => toast.error(cause instanceof Error ? cause.message : String(cause)))
              }} />
              {localEdit || savedVersion ? (
                <Button size="sm" disabled={copying || saving} onClick={() => void saveCopy()}>{t('files.save_as')}</Button>
              ) : null}
            </>
          ) : null}
          {isMarkdown ? (
            <Segmented
              compact
              aria-label={t('files.preview_markdown')}
              value={mdMode}
              onValueChange={setMdMode}
              options={[
                { value: 'source', label: t('files.edit_markdown_source') },
                { value: 'preview', label: t('files.preview_markdown') },
              ]}
            />
          ) : null}
          {selectedPath && !raster && !fileQuery.isError && !changedOnDisk ? (
            <IconButton
              icon="search"
              size="sm"
              active={findOpen}
              aria-label={t('input.find')}
              onClick={() => setFindOpen((prev) => !prev)}
            />
          ) : null}
          {dirty ? (
            <Button variant="primary" size="sm" disabled={saving || changedOnDisk || readOnly || fileQuery.isError} onClick={() => void saveFile()}>
              {saving ? t('common.saving') : t('actions.save')}
            </Button>
          ) : null}
        </div>
      </div>

      {changedOnDisk ? (
        <div role="alert" {...stylex.props(styles.subHeader)}>{t(moved ? 'files.workspace_changed' : 'files.changed_on_disk')}</div>
      ) : readOnly ? (
        <div role="status" {...stylex.props(styles.subHeader)}>{t('files.could_not_save_read_only', { path: selectedPath ?? '' })}</div>
      ) : null}

      {draft && draftState?.available && selectedPath ? (
        <div role="status" {...stylex.props(styles.subHeader)}>
          <span>{t(draftState.available.baseVersion === savedVersion ? 'files.draft_available' : 'files.draft_conflict')}</span>
          <Button size="sm" disabled={dirty || saving} onClick={() => {
            const restored = draft.restore()
            if (!restored) return
            if (restored.content === savedContent) {
              void draft.discardLocal()
              return
            }
            setMarkdown({ location, mode: 'source' })
            updateEdit(selectedPath, { owner, cwd, version: restored.baseVersion,
              revision: revision + 1, content: restored.content, draft })
          }}>{t('files.draft_restore')}</Button>
          <Button size="sm" disabled={saving} onClick={async () => {
            if (await askConfirm(t('files.draft_confirm_discard')) && draft.getSnapshot().available === draftState.available) {
              draft.discardAvailable()
            }
          }}>{t('files.draft_discard')}</Button>
        </div>
      ) : draftState?.status === 'failed' ? (
        <div role="alert" {...stylex.props(styles.subHeader)}>
          <span>{t('files.draft_failed')} {draftState.error}</span>
          <Button size="sm" onClick={() => draft?.retry()}>{t('common.retry')}</Button>
        </div>
      ) : draftState?.status === 'saved' && dirty ? (
        <div role="status" {...stylex.props(styles.subHeader)}>{t('files.draft_saved')}</div>
      ) : null}

      {findOpen && selectedPath && !raster && !fileQuery.isError && !changedOnDisk ? (
        <div {...stylex.props(styles.findReplaceBar)}>
          <div {...stylex.props(styles.findRow)}>
            <TextField
              size="compact"
              leadingIcon="search"
              value={findQuery}
              onChange={(e) => {
                setFindQuery(e.target.value)
                setActiveMatchIdx(0)
              }}
              placeholder={t('input.find')}
              xstyle={styles.flex1}
            />
            <IconButton
              icon="caseSensitive"
              size="xs"
              active={matchCase}
              aria-label={t('find.match_case', { shortcut: primaryShortcut('⌥⌘C', 'Ctrl+Alt+C') })}
              onClick={() => setMatchCase((v) => !v)}
            />
            <IconButton
              icon="wholeWord"
              size="xs"
              active={wholeWord}
              aria-label={t('find.match_whole_word', { shortcut: primaryShortcut('⌥⌘W', 'Ctrl+Alt+W') })}
              onClick={() => setWholeWord((v) => !v)}
            />
            <IconButton
              icon="regex"
              size="xs"
              active={useRegex}
              aria-label={t('find.use_regex', { shortcut: primaryShortcut('⌥⌘R', 'Ctrl+Alt+R') })}
              onClick={() => setUseRegex((v) => !v)}
            />
            <span
              style={{
                fontSize: 11,
                opacity: invalidRegex ? 1 : 0.7,
                color: invalidRegex ? 'var(--color-danger)' : undefined,
                paddingInline: 4,
              }}
            >
              {invalidRegex
                ? '!'
                : matches.length > 0
                  ? `${clampedMatchIdx + 1}/${matches.length}`
                  : '0'}
            </span>
            <IconButton
              icon="chevronUp"
              size="xs"
              disabled={matches.length === 0}
              aria-label={t('find.previous')}
              onClick={() =>
                setActiveMatchIdx((prev) =>
                  matches.length ? (prev - 1 + matches.length) % matches.length : 0,
                )
              }
            />
            <IconButton
              icon="chevronDown"
              size="xs"
              disabled={matches.length === 0}
              aria-label={t('find.next')}
              onClick={() =>
                setActiveMatchIdx((prev) => (matches.length ? (prev + 1) % matches.length : 0))
              }
            />
            <IconButton icon="x" size="xs" aria-label={t('actions.close')} onClick={() => setFindOpen(false)} />
          </div>
          <div {...stylex.props(styles.findRow)}>
            <TextField
              size="compact"
              leadingIcon="replace"
              value={replaceText}
              onChange={(e) => setReplaceText(e.target.value)}
              placeholder={t('input.replace')}
              xstyle={styles.flex1}
            />
            <Button variant="secondary" size="sm" disabled={matches.length === 0} onClick={replaceCurrent}>
              {t('find.replace')}
            </Button>
            <Button variant="secondary" size="sm" disabled={matches.length === 0} onClick={replaceAll}>
              {t('find.replace_all', { shortcut: primaryShortcut('⌥⌘Enter', 'Ctrl+Alt+Enter') })}
            </Button>
          </div>
        </div>
      ) : null}

      <div {...stylex.props(styles.splitBody)} style={{ flexDirection: stacked ? 'column' : 'row' }}>
        <div {...stylex.props(styles.mainPane)} style={stacked && !selectedPath ? { display: 'none' } : undefined}>
          {!selectedPath ? (
            <div {...stylex.props(styles.emptyCenter)}>{t('files.select_file')}</div>
          ) : raster ? (
            <div {...stylex.props(styles.emptyCenter)}>
              <TranscriptLinkContext.Provider value={{ cwd, onOpenLink: onHostLink ?? (() => {}) }}>
                <WorkspaceImage hostPath src={selectedPath} alt={selectedPath} />
              </TranscriptLinkContext.Provider>
            </div>
          ) : changedOnDisk && localEdit ? (
            <textarea
              readOnly
              aria-label={t(moved ? 'files.workspace_changed' : 'files.changed_on_disk')}
              style={{ flex: 1, padding: 12, fontFamily: 'var(--launcher-mono)', resize: 'none' }}
              value={localEdit.content}
            />
          ) : fileQuery.isPending ? (
            <div {...stylex.props(styles.emptyCenter)}>{t('files.loading_file')}</div>
          ) : fileQuery.isError ? (
            <div {...stylex.props(styles.emptyCenter)}>
              {fileQuery.error instanceof Error ? fileQuery.error.message : String(fileQuery.error)}
            </div>
          ) : isMarkdown && mdMode === 'preview' ? (
            <div {...stylex.props(styles.mdPreviewWrap)}>
              <TranscriptLinkContext.Provider value={{
                cwd,
                base: hostParent(cwd, selectedPath),
                onOpenLink: onHostLink ?? (() => {}),
              }}>
                <MarkdownView content={content} />
              </TranscriptLinkContext.Provider>
            </div>
          ) : readOnly ? (
            <textarea readOnly aria-label={selectedPath} style={{ flex: 1 }} value={content} />
          ) : (
            <Suspense fallback={<div {...stylex.props(styles.emptyCenter)}>{t('files.loading_editor')}</div>}>
              <LazyCodeFileSurface
                key={JSON.stringify([owner, cwd, selectedPath, revision])}
                path={selectedPath}
                location={location}
                contents={content}
                onChange={(next) => editContent(next, revision)}
              />
            </Suspense>
          )}
        </div>

        {!stacked && (
          <PanelResizeHandle
            side="right"
            floating={false}
            value={treeWidth}
            min={140}
            max={maxTreeWidth}
            label={t('files.resize_tree')}
            onChange={setTreeWidth}
          />
        )}

        <div {...stylex.props(styles.treePane)} style={stacked
          ? { height: selectedPath ? '32%' : '100%', borderTop: '1px solid var(--color-border)' }
          : { width: treeWidth }}>
          <Virtuoso
            style={{ flex: 1 }}
            data={treeEntries}
            itemContent={(idx, entry) => {
              const isOpen = entry.expanded || expanded.includes(entry.absolutePath)
              const isSelected = selectedPath === entry.relativePath
              return (
                <button
                  ref={(node) => {
                    if (node) treeRowRefs.current.set(idx, node)
                    else treeRowRefs.current.delete(idx)
                  }}
                  type="button"
                  tabIndex={idx === Math.min(treeFocusIndex, Math.max(0, treeEntries.length - 1)) ? 0 : -1}
                  onFocus={() => setTreeFocusIndex(idx)}
                  onClick={() => {
                    setTreeFocusIndex(idx)
                    if (entry.isDir) {
                      toggleDir(entry.absolutePath)
                    } else {
                      onSelectPath(entry.relativePath, dirty)
                    }
                  }}
                  onKeyDown={(e) => {
                    if (e.metaKey || e.ctrlKey || e.altKey) return
                    if (
                      e.key === 'ArrowUp' ||
                      e.key === 'ArrowDown' ||
                      e.key === 'ArrowLeft' ||
                      e.key === 'ArrowRight' ||
                      e.key === 'Home' ||
                      e.key === 'End'
                    ) {
                      e.preventDefault()
                      const navRows = treeEntries.map((row) => ({
                        depth: row.depth,
                        directory: row.isDir,
                        expanded: row.expanded || expanded.includes(row.absolutePath),
                      }))
                      const action = treeNavigationAction(navRows, idx, e.key as TreeNavigationKey)
                      if (action.toggle && treeEntries[action.index]?.isDir) {
                        toggleDir(treeEntries[action.index]!.absolutePath)
                      } else if (action.index >= 0 && action.index !== idx) {
                        setTreeFocusIndex(action.index)
                        treeRowRefs.current.get(action.index)?.focus()
                      }
                    }
                  }}
                  {...stylex.props(styles.treeRow, isSelected && styles.treeRowSelected)}
                  style={{ paddingLeft: 8 + entry.depth * 12 }}
                >
                  {entry.isDir ? (
                    <LauncherIcon name={isOpen ? 'folderOpen' : 'folder'} size="xs" />
                  ) : (
                    <FileTypeIcon path={entry.name} size="xs" />
                  )}
                  <span {...stylex.props(styles.treeName)}>{entry.name}</span>
                </button>
              )
            }}
          />
        </div>
      </div>
    </>
  )
}

function parseNumstatTotals(numstat: string): { additions: number; deletions: number } {
  let additions = 0
  let deletions = 0
  for (const line of numstat.split('\n')) {
    const firstTab = line.indexOf('\t')
    const secondTab = firstTab < 0 ? -1 : line.indexOf('\t', firstTab + 1)
    if (firstTab < 0 || secondTab < 0) continue
    const add = Number.parseInt(line.slice(0, firstTab), 10)
    const del = Number.parseInt(line.slice(firstTab + 1, secondTab), 10)
    if (Number.isFinite(add)) additions += add
    if (Number.isFinite(del)) deletions += del
  }
  return { additions, deletions }
}

const REVIEW_SOURCES: ReviewDiffSource[] = ['uncommitted', 'unstaged', 'staged', 'committed', 'branch']

function DiffSurface({
  panelWidth,
  active, cwd, source, selected, workspaceRoot, onTargetChange, onPublish,
}: {
  panelWidth: number
  active: boolean
  cwd: string
  source: ReviewDiffSource
  selected?: string
  workspaceRoot?: string
  onTargetChange: (source: ReviewDiffSource, repository?: string) => void
  onPublish: RightPanelProps['onPublish']
}) {
  const { t } = useI18n()
  const { client, config, phase } = useDaemon()
  const address = daemonScopeKey(config)
  const connected = Boolean(active && client && config && cwd && phase === 'connected')
  const queryClient = useQueryClient()
  const repos = useWorkspaceRepositories(cwd, connected)
  const target = selected ?? workspaceRoot
  const current = reviewRepository(repos.data?.entries ?? [], cwd, target)
  const root = current?.root
  const missing = Boolean(target && !root)
  const { busy, run } = useGitOperation(client, root)
  const unsaved = useUnsavedFiles(client, root)
  // Pin even the default checkout. If it disappears a refresh must never
  // switch the target of a pending action to another checkout.
  useEffect(() => {
    if (active && root && !selected && !repos.isFetching && !repos.isError) {
      onTargetChange(source, root)
    }
  }, [active, root, selected, repos.isFetching, repos.isError, onTargetChange, source])

  const diffRef = useRef<CodeDiffSurfaceHandle>(null)
  const [parsed, setParsed] = useState<{ patch: string; files: DiffSurfaceFile[] } | null>(null)
  const [selectedFileId, setSelectedFileId] = useState<string | null>(null)
  const [filter, setFilter] = useState('')
  const { askConfirm, dialogs } = useHostDialogs(JSON.stringify([active, root, source, unsaved, ...hostReadScope(client)]))
  const [requestedWidth, setTreeWidth] = useState(220)
  const { stacked, treeWidth, maxTreeWidth } = treeLayout(panelWidth, requestedWidth, 320)
  // Legacy daemons can only read the workspace checkout, never a nested target.
  const readable = Boolean(root) || (repos.data === null && (!selected || selected === workspaceRoot))
  const diffQuery = useQuery({
    queryKey: daemonKeys.workspaceDiff(address, cwd, source, root),
    queryFn: () => collectWorkspaceDiff(client!, cwd, source, root),
    enabled: connected && readable,
    staleTime: 5_000,
    refetchOnWindowFocus: true,
    retry: false,
  })
  const patch = diffQuery.data?.patch ?? ''
  const onFiles = useCallback((files: DiffSurfaceFile[]) => setParsed({ patch, files }), [patch])
  const files = useMemo(
    () => reviewFiles(parsed?.patch === patch ? parsed.files : [], diffQuery.data),
    [parsed, patch, diffQuery.data],
  )
  const disabled = !connected || busy || repos.isFetching || repos.isError || !current?.status
  const stageDisabled = disabled || diffQuery.isFetching || diffQuery.isError

  async function changeRepository(
    action: 'fetch' | 'pull' | 'stage' | 'unstage' | 'discardFile' | 'discardAll',
    path?: string,
  ) {
    if (!client || !root || disabled || (action === 'pull' && unsaved)) return
    if ((action === 'discardFile' || action === 'discardAll') && unsaved) {
      toast.error(t('repositories.save_before_discard'))
      return
    }
    const repo = repositoryLabel(cwd, root)
    const scope = action === 'discardAll' ? (reviewDiscardScope(source) ?? 'all') : (reviewDiscardScope(source) ?? 'all')
    let revision = ''
    let summary = ''
    const generation = client.generation
    if (action === 'discardFile' || action === 'discardAll') {
      if (action === 'discardFile' && (!path || stageDisabled)) return
      try {
        const plan = await prepareDiscard(client, cwd, root, path ?? null, scope)
        if (generation !== client.generation) return
        revision = plan.revision
        summary = plan.paths.slice(0, 12).join('\n')
        if (plan.paths.length > 12) summary += '\n… (+' + (plan.paths.length - 12) + ')'
      } catch (error) {
        toast.error(error instanceof Error ? error.message : String(error))
        return
      }
    }
    if (action === 'discardFile') {
      if (!path || stageDisabled) return
      const prompt = scope === 'unstaged'
        ? `${t('diff.discard_unstaged_file_confirm', { path })}\n\n${t('diff.discard_unstaged_file_detail', { repo })}`
        : `${t('diff.discard_file_confirm', { path })}\n\n${t('diff.discard_file_detail', { repo })}`
      if (!await askConfirm(prompt + '\n\n' + summary) || generation !== client.generation) return
    } else if (action === 'discardAll') {
      const prompt = scope === 'unstaged'
        ? `${t('repositories.discard_unstaged_all_confirm', { repo })}\n\n${t('repositories.discard_unstaged_all_detail')}`
        : `${t('repositories.discard_all_confirm', { repo })}\n\n${t('repositories.discard_all_detail')}`
      if (!await askConfirm(prompt + '\n\n' + summary) || generation !== client.generation) return
    }
    try {
      await run(async () => {
        try {
          if (action === 'fetch' || action === 'pull') {
            if (action === 'pull') await pullRepository(client, root)
            else await fetchRepository(client, root)
            toast.success(t(action === 'pull' ? 'repositories.pulled' : 'repositories.fetched', { repo }))
          } else if (action === 'discardAll') {
            await discardRepositoryChanges(client, cwd, root, scope, revision)
            toast.success(t(scope === 'unstaged' ? 'repositories.discarded_unstaged_all' : 'repositories.discarded_all', { repo }))
          } else if (action === 'discardFile' && path) {
            await discardReviewFile(client, cwd, root, path, scope, revision)
            toast.success(t('diff.discarded_file', { path }))
          } else if (path && !stageDisabled) {
            await setReviewFileStaged(client, cwd, root, path, action === 'stage')
          }
        } finally {
          await invalidateGitQueries(
            queryClient,
            address,
            cwd,
            action === 'pull' || action === 'discardAll' || action === 'discardFile',
            root,
          )
        }
      })
    } catch (error) {
      if (syncFailure(error) === 'repositories.busy') {
        toast.error(t('repositories.busy'))
      } else if (action === 'stage' || action === 'unstage') {
        toast.error(t(action === 'stage' ? 'diff.stage_failed' : 'diff.unstage_failed', { path: path ?? '', repo }))
      } else if (action === 'discardFile') {
        toast.error(t('diff.discard_failed', { path: path ?? '', repo }))
      } else if (action === 'discardAll') {
        toast.error(t('repositories.discard_failed', { repo }))
      } else {
        toast.error(t(syncFailure(error), { action: action === 'pull' ? 'Pull' : 'Fetch' }))
      }
    }
  }

  const totals = useMemo(
    () => parseNumstatTotals(diffQuery.data?.numstat ?? ''),
    [diffQuery.data?.numstat],
  )

  const filteredFiles = useMemo(() => {
    const q = filter.trim().toLowerCase()
    if (!q) return files
    return files.filter((f) => f.path.toLowerCase().includes(q))
  }, [files, filter])

  const sourceMenu: ActionMenuSection[] = [
    {
      items: REVIEW_SOURCES.map((kind) => ({
        id: kind,
        label: kind === 'branch' ? t('environment.compare_branch') : reviewDiffSourceLabel(kind, t),
        selected: source === kind,
        onSelect: () => {
          onTargetChange(kind, selected ?? root)
          setSelectedFileId(null)
        },
      })),
    },
  ]

  return (
    <>
      {dialogs}
      {repos.data ? (
        <RepositoryBar
          cwd={cwd}
          overview={repos.data}
          current={current}
          missing={missing}
          unsaved={unsaved}
          disabled={disabled}
          onSelect={(next) => {
            onTargetChange(source, next)
            setSelectedFileId(null)
            setFilter('')
          }}
          onPublish={onPublish}
          onSync={(pull) => void changeRepository(pull ? 'pull' : 'fetch')}
          onDiscardAll={() => void changeRepository('discardAll')}
        />
      ) : null}
      {repos.isError ? <span role="alert">{t('repositories.failed')}</span> : null}
      <div {...stylex.props(styles.subHeader)}>
        <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8, minWidth: 0 }}>
          <ActionMenu
            sections={sourceMenu}
            trigger={
              <MenuChip outlined>
                <LauncherIcon name="fileDiff" size="xs" />
                <span>{reviewDiffSourceLabel(source, t)}</span>
                <LauncherIcon name="chevronDown" size="xs" />
              </MenuChip>
            }
          />
          {totals.additions > 0 || totals.deletions > 0 ? (
            <span style={{ fontSize: 11, fontFamily: 'var(--launcher-mono)', display: 'inline-flex', gap: 5 }}>
              {totals.additions > 0 ? (
                <span style={{ color: 'var(--color-success)' }}>+{totals.additions}</span>
              ) : null}
              {totals.deletions > 0 ? (
                <span style={{ color: 'var(--color-danger)' }}>-{totals.deletions}</span>
              ) : null}
            </span>
          ) : null}
          {diffQuery.data && !diffQuery.data.completeContext && diffQuery.data.patch.length > 0 ? (
            <span style={{ fontSize: 11, color: 'var(--color-warning)' }}>
              {t('diff.truncated')}
            </span>
          ) : null}
        </div>
        <IconButton
          icon="rotateCw"
          size="sm"
          spin={diffQuery.isFetching || repos.isFetching || busy}
          disabled={!connected || busy || diffQuery.isFetching || repos.isFetching}
          aria-label={t('actions.refresh')}
          onClick={() => void invalidateGitQueries(queryClient, address, cwd)}
        />
      </div>

      <div {...stylex.props(styles.splitBody)} style={{ flexDirection: stacked ? 'column' : 'row' }}>
        <div {...stylex.props(styles.mainPane)}>
          {!connected ? (
            <div {...stylex.props(styles.emptyCenter)}>{t('web.daemon_connection_closed')}</div>
          ) : !readable && !repos.isPending ? (
            <div {...stylex.props(styles.emptyCenter)}>{t('diff.unavailable')}</div>
          ) : diffQuery.isPending ? (
            <div {...stylex.props(styles.emptyCenter)}>{t('diff.loading')}</div>
          ) : diffQuery.isError ? (
            <div {...stylex.props(styles.emptyCenter)}>
              {t('diff.unavailable')}
            </div>
          ) : !patch.trim() ? (
            <div {...stylex.props(styles.emptyCenter)}>{t('diff.empty')}</div>
          ) : (
            <Suspense fallback={<div {...stylex.props(styles.emptyCenter)}>{t('diff.loading')}</div>}>
              <LazyCodeDiffSurface
                ref={diffRef}
                patch={patch}
                completeContext={diffQuery.data?.completeContext ?? false}
                onFiles={onFiles}
              />
            </Suspense>
          )}
        </div>

        {files.length > 0 ? (
          <>
            {!stacked && (
              <PanelResizeHandle
                side="right"
                floating={false}
                value={treeWidth}
                min={140}
                max={maxTreeWidth}
                label={t('diff.resize_tree')}
                onChange={setTreeWidth}
              />
            )}
            <div {...stylex.props(styles.treePane)} style={stacked
              ? { height: '34%', borderTop: '1px solid var(--color-border)' }
              : { width: treeWidth }}>
              <div style={{ padding: 6 }}>
                <TextField
                  size="compact"
                  leadingIcon="search"
                  value={filter}
                  onChange={(e) => setFilter(e.target.value)}
                  placeholder={t('diff.filter_files')}
                />
              </div>
              <Virtuoso
                style={{ flex: 1 }}
                data={filteredFiles}
                computeItemKey={(_, file) => file.path}
                itemContent={(_idx, file) => (
                  <div style={{ display: 'flex', alignItems: 'center', paddingRight: 4 }}>
                    <button
                      type="button"
                      title={file.path}
                      onClick={() => {
                        setSelectedFileId(file.id)
                        diffRef.current?.scrollToFile(file.id)
                      }}
                      {...stylex.props(
                        styles.treeRow,
                        selectedFileId === file.id && styles.treeRowSelected,
                      )}
                      style={{ paddingLeft: 8, minWidth: 0, flex: 1 }}
                    >
                      <FileTypeIcon path={file.path} size="xs" />
                      <span {...stylex.props(styles.treeName)}>{file.path}</span>
                      <span style={{ fontSize: 10, opacity: 0.65 }}>{file.status}</span>
                    </button>
                    {root && (file.canStage || file.canUnstage || file.canDiscard) ? (
                      <>
                        {file.canStage ? (
                          <Button variant="ghost" size="sm" disabled={stageDisabled}
                            title={t('diff.stage_file', { path: file.path, repo: root })}
                            aria-label={t('diff.stage_file', { path: file.path, repo: root })}
                            onClick={() => void changeRepository('stage', file.path)}>+</Button>
                        ) : null}
                        {file.canUnstage ? (
                          <Button variant="ghost" size="sm" disabled={stageDisabled}
                            title={t('diff.unstage_file', { path: file.path, repo: root })}
                            aria-label={t('diff.unstage_file', { path: file.path, repo: root })}
                            onClick={() => void changeRepository('unstage', file.path)}>−</Button>
                        ) : null}
                        {file.canDiscard ? (
                          <Button variant="ghost" size="sm" disabled={stageDisabled}
                            title={t(source === 'unstaged' ? 'diff.discard_unstaged_file' : 'diff.discard_file', { path: file.path, repo: root })}
                            aria-label={t(source === 'unstaged' ? 'diff.discard_unstaged_file' : 'diff.discard_file', { path: file.path, repo: root })}
                            onClick={() => void changeRepository('discardFile', file.path)}>
                            <LauncherIcon name="rewind" size="xs" />
                          </Button>
                        ) : null}
                      </>
                    ) : null}
                  </div>
                )}
              />
            </div>
          </>
        ) : null}
      </div>
    </>
  )
}

function BackgroundGroups({
  items,
  onOpenHistory,
  onOpenItem,
  onStop,
}: {
  items: BackgroundWorkItem[]
  onOpenHistory?: () => void
  onOpenItem: (item: BackgroundWorkItem) => void
  onStop: RightPanelProps['onStopBackgroundWork']
}) {
  const { t } = useI18n()
  const processes: BackgroundWorkItem[] = []
  const agents: BackgroundWorkItem[] = []
  const finished: BackgroundWorkItem[] = []
  for (const entry of items) {
    if (!showInBackgroundList(entry, Boolean(onOpenHistory))) continue
    if (!isLiveBackgroundStatus(entry.status)) finished.push(entry)
    else if (entry.key.kind === 'subagent') agents.push(entry)
    else processes.push(entry)
  }

  function row(entry: BackgroundWorkItem) {
    const key = backgroundKeyId(entry.key)
    return (
      <div key={key} {...stylex.props(styles.workRow)}>
        <Button variant="ghost" size="sm" xstyle={styles.workButton}
          title={entry.title} onClick={() => onOpenItem(entry)}>
          <LauncherIcon name={entry.key.kind === 'subagent' ? 'sparkle' : 'terminalSquare'} size="xs" />
          <span {...stylex.props(styles.tabTitle)}>{entry.title}</span>
          <span>{t(backgroundStatusKey(entry.status))}</span>
        </Button>
        {canStopBackgroundWork(entry) ? (
          <IconButton icon="stop" size="sm" aria-label={t('background.stop_named', { name: entry.title })}
            onClick={() => void onStop(entry)} />
        ) : null}
      </div>
    )
  }

  return (
    <>
      <section>
        <div {...stylex.props(styles.agentHeader)}>
          <h3 {...stylex.props(styles.workHeading, styles.workGroup)}>
            <LauncherIcon name="sparkle" size="sm" />
            {t('background.agents')} ({agents.length})
          </h3>
          {onOpenHistory ? (
            <Button variant="ghost" size="sm" onClick={onOpenHistory}
              title={t('background.history')} aria-label={t('background.history')}>
              {t('background.more')}
              <LauncherIcon name="chevronRight" size="xs" />
            </Button>
          ) : null}
        </div>
        {agents.map(row)}
      </section>
      <section>
        <h3 {...stylex.props(styles.workHeading, styles.workGroup)}>
          <LauncherIcon name="terminalSquare" size="sm" />
          {t('background.processes')} ({processes.length})
        </h3>
        {processes.map(row)}
      </section>
      {finished.length ? (
        <details>
          <summary {...stylex.props(styles.workHeading, styles.disclosure)}>
            {t('background.finished')} ({finished.length})
          </summary>
          {finished.map(row)}
        </details>
      ) : null}
    </>
  )
}

function BackgroundSurface({
  onOpenHistory,
  items,
  selectedKey,
  onSelectItem,
  onStop,
}: {
  onOpenHistory?: () => void
  items: BackgroundWorkItem[]
  selectedKey: string
  onSelectItem: (key: string) => void
  onStop: (item: BackgroundWorkItem) => Promise<void>
}) {
  const { t } = useI18n()
  const [nowMs, setNowMs] = useState(() => Date.now())
  const item = items.find((entry) => backgroundKeyId(entry.key) === selectedKey)
  const isLive = Boolean(item && isLiveBackgroundStatus(item.status))

  useEffect(() => {
    if (!isLive) return
    const timer = window.setInterval(() => setNowMs(Date.now()), 1_000)
    return () => window.clearInterval(timer)
  }, [isLive])

  if (!item) {
    return (
      <div {...stylex.props(styles.bgBody)}>
        <BackgroundGroups
          items={items}
          onOpenHistory={onOpenHistory}
          onOpenItem={(entry) => onSelectItem(backgroundKeyId(entry.key))}
          onStop={onStop}
        />
      </div>
    )
  }

  const elapsedSec = Math.max(
    0,
    Math.floor(((item.durationMs ?? (isLive ? nowMs : item.updatedAtMs) - item.startedAtMs)) / 1_000),
  )

  return (
    <div {...stylex.props(styles.bgBody)}>
      <div {...stylex.props(styles.historyControls)}>
        <Button size="sm" variant="ghost" onClick={() => onSelectItem('')}>
          <LauncherIcon name="arrowLeft" size="xs" />
          {t('background.title')}
        </Button>
        {onOpenHistory ? (
          <Button variant="secondary" size="sm" onClick={onOpenHistory}>{t('background.history')}</Button>
        ) : null}
      </div>
      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8 }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 8, minWidth: 0 }}>
          {isLive ? <PulseDot /> : null}
          <strong style={{ fontSize: 13 }}>{item.title}</strong>
          <span style={{ fontSize: 11, opacity: 0.7 }}>
            {t(backgroundStatusKey(item.status))} · {formatWorkingElapsed(elapsedSec, t)}
            {item.exitCode != null ? ` · exit ${item.exitCode}` : ''}
          </span>
        </div>
        {canStopBackgroundWork(item) ? (
          <Button variant="destructive" size="sm" onClick={() => void onStop(item)}>
            {t('background.stop')}
          </Button>
        ) : null}
      </div>
      <WorkDetails item={item} />
      {item.outputTruncated ? (
        <span style={{ fontSize: 11, color: 'var(--color-warning)' }}>{t('diff.truncated')}</span>
      ) : null}
      <pre {...stylex.props(styles.bgLog)}>
        {item.output ? stripAnsi(item.output) : t('background.no_output')}
      </pre>
    </div>
  )
}

function WorkDetails({ item }: { item: BackgroundWorkItem }) {
  return (
    <>
      {(item.role || item.model || item.cwd) ? (
        <div style={{ display: 'flex', flexWrap: 'wrap', gap: 10, fontSize: 11, opacity: 0.72 }}>
          {item.role ? <span>{item.role}</span> : null}
          {item.model ? <span style={{ fontFamily: 'var(--launcher-mono)' }}>{item.model}</span> : null}
          {item.cwd ? <span style={{ fontFamily: 'var(--launcher-mono)' }}>{item.cwd}</span> : null}
        </div>
      ) : null}
      {item.detail && item.detail !== item.output ? (
        <div style={{ fontSize: 12, opacity: 0.85 }}>{item.detail}</div>
      ) : null}
      {item.command ? (
        <code style={{ fontSize: 11, opacity: 0.75, fontFamily: 'var(--launcher-mono)', whiteSpace: 'pre-wrap' }}>
          {item.command}
        </code>
      ) : null}
    </>
  )
}

function SubagentHistory({ client, scope, sessionId, backgroundWork }: {
  client: LauncherClient
  scope: [string, number]
  sessionId: string
  backgroundWork: BackgroundWorkItem[]
}) {
  const { t, locale } = useI18n()
  const [page, setPage] = useState(firstSubagentPage)
  const query = useQuery(subagentHistoryQuery(client, scope, sessionId, page))
  const recordId = page.record?.id
  // Output pages carry no metadata. The exclusive before cursor seeks straight
  // to this run even after newer runs have pushed it off the original page.
  const lookup = subagentHistoryQuery(client, scope, sessionId, {
    before: recordId === undefined ? [] : [recordId + 1], offsets: [],
  })
  const metadata = useQuery({
    ...lookup,
    queryKey: [...lookup.queryKey, 'record'],
    enabled: false,
    queryFn: async () => {
      const result = await lookup.queryFn()
      const row = result.type === 'subagentHistory'
        ? result.entries.find((entry) => entry.id === recordId) : undefined
      if (!row) throw new Error(t('background.unavailable'))
      return row
    },
  })
  const item = metadata.data?.item ?? page.record?.item
  const fetching = query.isFetching || metadata.isFetching
  const error = query.error ?? metadata.error
  function refresh() {
    void query.refetch()
    if (recordId !== undefined) void metadata.refetch()
  }

  // The daemon pages both active and finished runs by durable record ID.
  // Local children signal lifecycle changes only, never supply additional rows.
  const runs = JSON.stringify(backgroundWork
    .filter((entry) => entry.key.kind === 'subagent')
    .map((entry) => [entry.key.providerId, entry.startedAtMs, entry.status]))
  const previousRuns = useRef(runs)
  const { refetch } = query
  const { refetch: refreshMetadata } = metadata
  useEffect(() => {
    if (previousRuns.current === runs || fetching) return
    previousRuns.current = runs
    // Leave the current output page and its text selection intact.
    if (!item) void refetch()
    else if (isLiveBackgroundStatus(item.status)) void refreshMetadata()
  }, [runs, fetching, item, refetch, refreshMetadata])

  const data = query.data
  const nav = subagentNavigation(page, data)
  const date = (ms: number) => new Date(ms).toLocaleString(locale)
  return (
    <div key={page.record?.id ?? 'list'} {...stylex.props(styles.bgBody)}>
      <div {...stylex.props(styles.historyControls)}>
        {item ? (
          <Button variant="ghost" size="sm" onClick={() => setPage(nav.list)}>
            <LauncherIcon name="arrowLeft" size="xs" />
            {t('background.back_to_history')}
          </Button>
        ) : null}
        <IconButton
          icon="rotateCw" size="sm" aria-label={t('common.refresh')} xstyle={styles.refreshHistory}
          disabled={fetching} onClick={refresh}
        />
      </div>
      {item ? (
        <>
          <strong>{item.title}</strong>
          <span {...stylex.props(styles.historyControls)}>
            #{page.record?.id} · {t(backgroundStatusKey(item.status))} · {date(item.startedAtMs)}
          </span>
          <WorkDetails item={item} />
          {item.outputTruncated ? <span>{t('background.output_truncated')}</span> : null}
        </>
      ) : null}
      {nav.previous || nav.next ? (
        <div {...stylex.props(styles.historyControls)}>
          <Button size="sm" disabled={!nav.previous} onClick={() => nav.previous && setPage(nav.previous)}>
            {t(item ? 'background.previous_page' : 'background.later')}
          </Button>
          <span role="status">{t('background.page', { number: nav.number })}</span>
          <Button size="sm" disabled={!nav.next} onClick={() => nav.next && setPage(nav.next)}>
            {t(item ? 'background.next_page' : 'background.earlier')}
          </Button>
        </div>
      ) : null}
      {error ? (
        <div role="alert" {...stylex.props(styles.historyControls)}>
          {error.message}
          <Button size="sm" disabled={fetching} onClick={refresh}>{t('common.retry')}</Button>
        </div>
      ) : null}
      {query.isPending ? <div role="status">{t('common.loading')}</div> : null}
      {data?.type === 'subagentHistory' ? (
        data.entries.length ? data.entries.map((record) => (
          <button
            type="button"
            key={record.id}
            {...stylex.props(styles.historyRow)}
            onClick={() => setPage({ ...nav.list, record })}
          >
            <strong>{record.item.title}</strong>
            <span {...stylex.props(styles.historyControls)}>
              #{record.id} · {[t(backgroundStatusKey(record.item.status)), record.item.role, record.item.model, date(record.item.startedAtMs)]
                .filter(Boolean).join(' · ')}
            </span>
          </button>
        )) : <div {...stylex.props(styles.emptyCenter)}>{t('background.no_history')}</div>
      ) : data?.type === 'subagentOutput' ? (
        <pre key={nav.number} role="region" aria-label={t('background.output')} tabIndex={0} {...stylex.props(styles.bgLog)}>
          {data.totalBytes ? stripAnsi(data.text) : t('background.no_output')}
        </pre>
      ) : null}
    </div>
  )
}
