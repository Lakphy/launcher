import * as stylex from '@stylexjs/stylex'
import type {
  AgentInvocation,
  AgentSession,
  ComposerDrafts,
  ComposerDraftTarget,
  MessageAttachment,
  Project,
  ProviderKind,
  ProviderSessionSummary,
  ReviewDiffSource,
  TerminalInfo,
} from '@launcher/client'
import { useQueryClient } from '@tanstack/react-query'
import { toast } from '@ui-sdk/react/toast'
import {
  useCallback,
  useEffect,
  useEffectEvent,
  useMemo,
  useRef,
  useState,
} from 'react'
import {
  useComposerDrafts,
  useDaemonSettings,
  useProviderDetections,
  useProviderProbes,
  useSession,
  useTaskState,
  useWorkspaceGitAccess,
} from '@/hooks/use-daemon-data'
import { useCopyFeedback } from '@/hooks/use-copy-feedback'
import { invalidateGitQueries, useUnsavedFiles } from '@/hooks/use-git-operation'
import { useDocumentTitle } from '@/hooks/use-document-title'
import {
  createProject,
  createProjectlessWorkspace,
  createResumedSession,
  createSession,
  daemonKeys,
  displayTitle,
  loadProviderSessionHistory,
  persistProject,
  providerCursorId,
  removeSession,
  renameSessionRuntime,
  sessionCwd,
  type TaskState,
  type WorkspaceRepositories,
} from '@/lib/daemon-api'
import { useDaemon } from '@/lib/daemon-context'
import { reviewRepository } from '@/lib/git-review'
import { backgroundStatusKey, useI18n } from '@/lib/i18n'
import {
  composerDraftFor,
  composerDraftId,
  ComposerDraftWriter,
  mergeDeferredDraft,
  publishSavedDraft,
  queueDraftWrite,
  releaseSavedDraft,
  type DeferredDraftEdit,
  type DraftInput,
} from '@/lib/composer-drafts'
import {
  browserNavigationStorage,
  taskRemovalDestination,
  writeRememberedNavigation,
} from '@/lib/navigation-memory'
import { isProjectlessProject, projectDisplayName } from '@/lib/project-presentation'
import { openFileInPanel } from '@/lib/right-panel-state'
import {
  isProviderSettingsPage,
  providerKindFromSettingsPage,
  stripSessionFromHistory,
  useAppRouter,
  type SettingsPageId,
} from '@/lib/router'
import { useRuntime } from '@/lib/runtime-context'
import { canStopBackgroundWork, isLiveBackgroundStatus, supportsSubagentHistory, type BackgroundWorkItem } from '@launcher/client'
import { pressEscapeStop, type EscapeStopArm } from '@/lib/escape-stop'
import {
  browserComposerPreferenceStorage,
  readComposerPreferences,
  rememberComposerSession,
  writeComposerPreferences,
} from '@launcher/client/composer-preferences'
import type { TranscriptLinkRoute } from '@/lib/transcript-links'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { CommandPalette } from './command-palette'
import { CommitDialog } from './commit-dialog'
import { Composer } from './composer'
import { DaemonFilePicker } from './daemon-file-picker'
import { LauncherIcon, providerMeta } from './launcher-icon'
import { PanelResizeHandle } from './panel-resize-handle'
import {
  Button,
  FloatingPopover,
  HintTooltip,
  IconButton,
  PulseDot,
} from './primitives'
import { RightPanel, type RightPanelTab } from './right-panel'
import { SettingsView } from './settings-view'
import { Sidebar } from './sidebar'
import { TaskSwitcher } from './task-switcher'
import { Transcript } from './transcript'

const EMPTY_PROJECTS: Project[] = []
const EMPTY_SESSIONS: AgentSession[] = []
const MAIN_PANEL_MIN_WIDTH = 360

function readStoredBool(key: string, fallback: boolean): boolean {
  try {
    const raw = window.localStorage.getItem(key)
    if (raw === 'true') return true
    if (raw === 'false') return false
    return fallback
  } catch {
    return fallback
  }
}

function readStoredWidth(key: string, fallback: number, min: number, max: number): number {
  try {
    const n = Number(window.localStorage.getItem(key))
    return Number.isFinite(n) ? Math.max(min, Math.min(max, Math.round(n))) : fallback
  } catch {
    return fallback
  }
}

const styles = stylex.create({
  shell: {
    width: '100%',
    height: '100%',
    display: 'flex',
    backgroundColor: colors.sidebar,
    color: colors.text,
    overflow: 'hidden',
    position: 'relative',
  },
  mainSlot: {
    flex: 1,
    minWidth: 320,
    height: '100%',
    display: 'flex',
    flexDirection: 'column',
    position: 'relative',
  },
  titlebar: {
    height: 36,
    paddingInline: 8,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 8,
    flexShrink: 0,
  },
  titlebarLeft: {
    display: 'flex',
    alignItems: 'center',
    gap: 4,
    minWidth: 0,
  },
  titleText: {
    fontSize: fonts.body,
    lineHeight: fonts.bodyLine,
    fontWeight: 600,
    color: colors.text,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
    paddingInline: 4,
  },
  titlebarRight: {
    display: 'flex',
    alignItems: 'center',
    gap: 4,
    flexShrink: 0,
  },
  mainBodyInset: {
    flex: 1,
    minHeight: 0,
    width: '100%',
    paddingRight: 4,
    paddingBottom: 4,
    display: 'flex',
    flexDirection: 'column',
  },
  mainBodyLeftInset: {
    paddingLeft: 4,
  },
  floatingCard: {
    flex: 1,
    minHeight: 0,
    width: '100%',
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.surface,
    display: 'flex',
    flexDirection: 'column',
    overflow: 'hidden',
    position: 'relative',
  },
  emptyCanvas: {
    flex: 1,
    minHeight: 0,
    display: 'flex',
    flexDirection: 'column',
    alignItems: 'center',
    justifyContent: 'center',
    gap: 14,
    padding: 24,
    textAlign: 'center',
  },
  emptyHeading: {
    margin: 0,
    fontSize: fonts.pageTitle,
    lineHeight: fonts.pageTitleLine,
    fontWeight: 600,
    color: colors.text,
  },
  emptyDesc: {
    margin: 0,
    maxWidth: 380,
    fontSize: fonts.body,
    lineHeight: fonts.bodyLine,
    color: colors.textTertiary,
  },
  envPopover: {
    width: 300,
    maxHeight: 'min(70vh, 520px)',
    overflowY: 'auto',
    padding: 12,
    display: 'flex',
    flexDirection: 'column',
    gap: 10,
  },
  envRow: {
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 8,
    fontSize: fonts.subhead,
    color: colors.textSecondary,
  },
  envMono: {
    fontFamily: fonts.mono,
    fontSize: fonts.caption,
    color: colors.textTertiary,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
    maxWidth: 170,
  },
  bgItemRow: {
    width: '100%',
    paddingBlock: 6,
    paddingInline: 8,
    borderRadius: radii.sm,
    backgroundColor: {
      default: colors.surface,
      ':hover': colors.overlay,
    },
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 8,
    fontSize: fonts.subhead,
    cursor: 'pointer',
    textAlign: 'left',
    transitionProperty: 'background-color, border-color, transform',
    transitionDuration: '120ms',
    transform: {
      default: 'scale(1)',
      ':active': 'scale(0.99)',
    },
  },
})

interface SessionRightPanelState {
  tabs: RightPanelTab[]
  activeTabId: string | null
}

function terminalTab(cwd: string, title: string, shell?: TerminalInfo): RightPanelTab {
  const id = shell?.terminalId ?? crypto.randomUUID()
  return {
    id, kind: 'terminal', title,
    target: { terminalId: id, runtimeId: shell?.runtimeId ?? crypto.randomUUID(), cwd, existing: !!shell },
  }
}

export function LauncherApp() {
  const { t } = useI18n()
  const { client, config, phase } = useDaemon()
  const queryClient = useQueryClient()
  const router = useAppRouter()
  const runtime = useRuntime()

  const taskStateQuery = useTaskState()
  const settingsQuery = useDaemonSettings()
  const composerDraftsQuery = useComposerDrafts()
  const probes = useProviderProbes()
  const detections = useProviderDetections()
  const { copyText } = useCopyFeedback()

  const projects = taskStateQuery.data?.projects ?? EMPTY_PROJECTS
  const sessions = taskStateQuery.data?.sessions ?? EMPTY_SESSIONS
  const projectlessRoot = taskStateQuery.data?.projectlessRoot ?? null
  const settings = settingsQuery.data

  const [viewportWidth, setViewportWidth] = useState(() =>
    typeof window === 'undefined' ? 1440 : window.innerWidth,
  )
  useEffect(() => {
    const onResize = () => setViewportWidth(window.innerWidth)
    window.addEventListener('resize', onResize)
    return () => window.removeEventListener('resize', onResize)
  }, [])

  const [sidebarOpen, setSidebarOpenState] = useState(() =>
    readStoredBool('launcher.layout.sidebar-open', true),
  )
  const [sidebarWidth, setSidebarWidthState] = useState(() =>
    readStoredWidth('launcher.layout.sidebar-width', 252, 216, 420),
  )
  const [rightPanelOpen, setRightPanelOpenState] = useState(() =>
    readStoredBool('launcher.layout.right-panel-open', false),
  )
  const [rightPanelWidth, setRightPanelWidthState] = useState(() =>
    readStoredWidth('launcher.layout.right-panel-width', 460, 280, 1000),
  )

  const setSidebarOpen = useCallback((next: boolean | ((prev: boolean) => boolean)) => {
    setSidebarOpenState((prev) => {
      const value = typeof next === 'function' ? next(prev) : next
      try {
        window.localStorage.setItem('launcher.layout.sidebar-open', String(value))
      } catch {
        // ignore
      }
      return value
    })
  }, [])

  const setSidebarWidth = useCallback((next: number | ((prev: number) => number)) => {
    setSidebarWidthState((prev) => {
      const value = typeof next === 'function' ? next(prev) : next
      try {
        window.localStorage.setItem('launcher.layout.sidebar-width', String(Math.round(value)))
      } catch {
        // ignore
      }
      return value
    })
  }, [])

  const setRightPanelOpen = useCallback((next: boolean | ((prev: boolean) => boolean)) => {
    setRightPanelOpenState((prev) => {
      const value = typeof next === 'function' ? next(prev) : next
      try {
        window.localStorage.setItem('launcher.layout.right-panel-open', String(value))
      } catch {
        // ignore
      }
      return value
    })
  }, [])

  const setRightPanelWidth = useCallback((next: number | ((prev: number) => number)) => {
    setRightPanelWidthState((prev) => {
      const value = typeof next === 'function' ? next(prev) : next
      try {
        window.localStorage.setItem('launcher.layout.right-panel-width', String(Math.round(value)))
      } catch {
        // ignore
      }
      return value
    })
  }, [])

  const clampedWidths = useMemo(() => {
    const available = Math.max(0, viewportWidth - MAIN_PANEL_MIN_WIDTH)
    let sw = sidebarOpen ? sidebarWidth : 0
    let rw = rightPanelOpen ? rightPanelWidth : 0
    if (sw + rw > available) {
      if (rw > 0) {
        rw = Math.max(240, Math.min(rw, Math.max(0, available - (sw > 0 ? Math.min(sw, 240) : 0))))
      }
      if (sw > 0 && sw + rw > available) {
        sw = Math.max(180, Math.min(sw, Math.max(0, available - rw)))
      }
    }
    return { sidebar: sw, rightPanel: rw }
  }, [viewportWidth, sidebarOpen, sidebarWidth, rightPanelOpen, rightPanelWidth])

  const [rightPanelBySession, setRightPanelBySession] = useState<
    Record<string, SessionRightPanelState>
  >({})

  const [paletteOpen, setPaletteOpen] = useState(false)
  const [paletteMode, setPaletteMode] = useState<'commands' | 'resume'>('commands')
  const [addProjectOpen, setAddProjectOpen] = useState(false)
  const [commitTarget, setCommitTarget] = useState<{
    address: string
    cwd: string
    repository: string | null
    checkoutRoot: string | null
    pushOnly: boolean
    invocation: AgentInvocation | null
  } | null>(null)
  const commitDialogOpen = Boolean(commitTarget && commitTarget.address === config?.address)
  const [modelPickerOpen, setModelPickerOpen] = useState(false)
  const [usageOpen, setUsageOpen] = useState(false)
  const [findOpen, setFindOpen] = useState(false)
  const [switcherOpen, setSwitcherOpen] = useState(false)
  const [switcherIndex, setSwitcherIndex] = useState(0)
  const globalEscapeArmRef = useRef<EscapeStopArm | null>(null)

  const [draftOverrides, setDraftOverrides] = useState<Record<string, DraftInput>>({})
  // A preflight response closes over the editor at submission time. Read
  // newer edits by that original key, even after switching tasks.
  const latestDrafts = useRef(draftOverrides)
  const draftPersistTimers = useRef<Map<string, number>>(new Map())
  const draftWrites = useRef(new Map<string, Promise<void>>())
  const draftWriters = useRef(new Map<string, ComposerDraftWriter>())
  useEffect(() => {
    const settled = () => {
      if (draftPersistTimers.current.size || draftWrites.current.size) return false
      for (const writer of draftWriters.current.values()) {
        if (writer.failed) return false
      }
      return true
    }
    const unregister = client?.service?.registerSaveGuard(settled)
    const beforeUnload = (event: BeforeUnloadEvent) => {
      if (!settled()) event.preventDefault()
    }
    window.addEventListener('beforeunload', beforeUnload)
    return () => {
      unregister?.()
      window.removeEventListener('beforeunload', beforeUnload)
    }
  }, [client])
  const [draftSession, setDraftSession] = useState<AgentSession | null>(null)
  const composerRef = useRef<HTMLTextAreaElement>(null)

  const providerInstalled = useMemo(() => {
    const map: Partial<Record<ProviderKind, boolean>> = {}
    for (const [k, v] of Object.entries(detections.data)) {
      if (v) map[k as ProviderKind] = v.installed
    }
    return map
  }, [detections.data])

  const daemonAddress = config?.address ?? 'local'
  const disabledProviders = useMemo(
    () => settings?.disabled_providers ?? [],
    [settings?.disabled_providers],
  )
  const defaultProvider: ProviderKind = useMemo(() => {
    const prefs = readComposerPreferences(browserComposerPreferenceStorage(), daemonAddress)
    const candidates: ProviderKind[] = [
      ...(prefs.lastProvider ? [prefs.lastProvider] : []),
      'codex',
      'claude',
      'cursor',
      'antigravity',
      'amp',
      'openCode',
      'deepSeek',
      'grok',
      'kimi',
      'pi',
      'ohMyPi',
      'fx',
    ]
    const installedMatch = candidates.find(
      (id) => !disabledProviders.includes(id) && providerInstalled[id] === true,
    )
    if (installedMatch) return installedMatch
    return candidates.find((id) => !disabledProviders.includes(id)) ?? 'codex'
  }, [daemonAddress, disabledProviders, providerInstalled])

  const effectiveDraftSession =
    draftSession && !sessions.some((s) => s.id === draftSession.id) ? draftSession : null
  const routeSessionId = router.route.sessionId
  const activeSessionSummary = useMemo(
    () => sessions.find((s) => s.id === routeSessionId) ?? sessions[0] ?? null,
    [sessions, routeSessionId],
  )
  const implicitBlankSession = useMemo(() => {
    if (effectiveDraftSession || activeSessionSummary || projects.length === 0) return null
    const fresh = createSession(projects[0]!.id, defaultProvider, false)
    const prefs = readComposerPreferences(browserComposerPreferenceStorage(), daemonAddress)
    if (prefs.lastProvider === defaultProvider && prefs.lastModel) {
      fresh.model = prefs.lastModel
      fresh.reasoning_effort = prefs.lastReasoningEffort
      fresh.service_tier = prefs.lastServiceTier
      fresh.context_window = prefs.lastContextWindow
    }
    return fresh
  }, [effectiveDraftSession, activeSessionSummary, projects, defaultProvider, daemonAddress])

  const isBlankDraft = Boolean(effectiveDraftSession || implicitBlankSession)
  const effectiveSessionId =
    effectiveDraftSession?.id ?? activeSessionSummary?.id ?? implicitBlankSession?.id ?? null
  const hydratedSessionQuery = useSession(
    isBlankDraft ? undefined : (activeSessionSummary?.id ?? undefined),
  )
  const activeSession =
    effectiveDraftSession ??
    hydratedSessionQuery.data ??
    activeSessionSummary ??
    implicitBlankSession

  const activeProject = useMemo(() => {
    if (activeSession) {
      return projects.find((p) => p.id === activeSession.project_id) ?? null
    }
    return projects[0] ?? null
  }, [activeSession, projects])

  const activeCwd = useMemo(() => {
    if (!activeProject) return null
    if (!activeSession) return activeProject.path
    return sessionCwd(activeSession, activeProject)
  }, [activeProject, activeSession])

  const isChatRoute = router.route.kind === 'chat'
  const projectless = activeProject && isProjectlessProject(activeProject, projectlessRoot)
  const git = useWorkspaceGitAccess(
    isChatRoute && activeCwd && !projectless ? activeCwd : undefined,
  )
  const { branches: { data: branchSnapshot }, canReview, outsideCheckout } = git
  const hasUnsavedFiles = useUnsavedFiles(client, branchSnapshot?.repository ?? activeCwd)

  if (effectiveDraftSession?.workspace?.kind === 'newWorktree' && (projectless || outsideCheckout)) {
    setDraftSession({ ...effectiveDraftSession, workspace: { kind: 'local' } })
  }

  const { attachSession } = runtime
  useEffect(() => {
    if (!effectiveDraftSession && activeSession && !implicitBlankSession) {
      void attachSession(activeSession)
    }
    for (const candidate of sessions) {
      if (
        candidate.status === 'connecting' ||
        candidate.status === 'working' ||
        candidate.status === 'waiting' ||
        candidate.status === 'background'
      ) {
        void attachSession(candidate)
      }
    }
  }, [effectiveDraftSession, implicitBlankSession, activeSession, sessions, attachSession])

  useEffect(() => {
    if (!config || !activeSession || isBlankDraft) return
    writeRememberedNavigation(browserNavigationStorage(), config.address, {
      kind: 'session',
      sessionId: activeSession.id,
    })
  }, [config, activeSession, isBlankDraft])

  const isSettingsRoute = router.route.kind === 'settings'
  const settingsPage: SettingsPageId | null =
    router.route.kind === 'settings' ? router.route.page : null
  const isProviderTwoCard = Boolean(settingsPage && isProviderSettingsPage(settingsPage))

  const settingsPageTitle = useMemo(() => {
    if (!settingsPage) return null
    const pk = providerKindFromSettingsPage(settingsPage)
    if (pk) return providerMeta(pk).name
    if (settingsPage === 'usage') return t('settings.usage')
    if (settingsPage === 'quota') return t('settings.quota')
    if (settingsPage === 'appearance') return t('settings.appearance')
    if (settingsPage === 'daemon') return 'launcher-daemon'
    return t('settings.general')
  }, [settingsPage, t])

  const pageTitle = isSettingsRoute
    ? (settingsPageTitle ?? t('settings.general'))
    : activeSession
      ? displayTitle(activeSession)
      : t('session.new_task')
  useDocumentTitle(pageTitle)

  const buildFreshDraftSession = useCallback(
    (projectId: string) => {
      const fresh = createSession(projectId, defaultProvider, false)
      const prefs = readComposerPreferences(browserComposerPreferenceStorage(), daemonAddress)
      if (prefs.lastProvider === defaultProvider && prefs.lastModel) {
        fresh.model = prefs.lastModel
        fresh.reasoning_effort = prefs.lastReasoningEffort
        fresh.service_tier = prefs.lastServiceTier
        fresh.context_window = prefs.lastContextWindow
      }
      return fresh
    },
    [defaultProvider, daemonAddress],
  )

  const handleNewTask = useCallback(
    (projectId?: string) => {
      const targetProject =
        (projectId ? projects.find((p) => p.id === projectId) : activeProject) ??
        projects[0] ??
        null
      if (!targetProject) {
        setAddProjectOpen(true)
        return
      }
      const fresh = buildFreshDraftSession(targetProject.id)
      setDraftSession(fresh)
      router.navigate({ kind: 'chat', sessionId: fresh.id })
      window.setTimeout(() => composerRef.current?.focus(), 0)
    },
    [projects, activeProject, buildFreshDraftSession, router],
  )

  const handleSelectSession = useCallback(
    (sessionId: string) => {
      setDraftSession(null)
      setFindOpen(false)
      router.navigate({ kind: 'chat', sessionId })
    },
    [router],
  )

  const handleAddProjectPath = useCallback(
    async (path: string, options: { projectless?: boolean } = {}) => {
      if (!client || !config) return
      try {
        const candidate = createProject(path, options)
        const { project, taskState } = await persistProject(client, candidate)
        queryClient.setQueryData<TaskState>(daemonKeys.taskState(config.address), taskState)
        const fresh = buildFreshDraftSession(project.id)
        setDraftSession(fresh)
        router.navigate({ kind: 'chat', sessionId: fresh.id })
        if (!options.projectless) {
          toast.success(`Opened ${project.name}`)
        }
      } catch (cause) {
        toast.error(cause instanceof Error ? cause.message : String(cause))
      }
    },
    [client, config, queryClient, buildFreshDraftSession, router],
  )

  const handleCreateProjectless = useCallback(async () => {
    if (!client) return
    try {
      const cwd = await createProjectlessWorkspace(client)
      await handleAddProjectPath(cwd, { projectless: true })
    } catch (cause) {
      toast.error(cause instanceof Error ? cause.message : String(cause))
    }
  }, [client, handleAddProjectPath])

  // A daemon connection has one subscription per terminal. Do not offer
  // another tab for a shell that is already attached in a different task.
  const openTerminalIds = useMemo(() => new Set(Object.values(rightPanelBySession)
    .flatMap(({ tabs }) => tabs.filter((tab) => tab.kind === 'terminal').map((tab) => tab.id))),
  [rightPanelBySession])

  const openRightPanelTab = useCallback(
    (tab: RightPanelTab) => {
      if (!effectiveSessionId) return
      setRightPanelOpen(true)
      if (tab.kind === 'diff') setRightPanelWidth((w) => Math.max(w, 820))
      if (tab.kind === 'files') setRightPanelWidth((w) => Math.max(w, 500))
      setRightPanelBySession((prev) => {
        const existing = prev[effectiveSessionId] ?? { tabs: [], activeTabId: null }
        const reusable =
          tab.kind === 'files'
            ? existing.tabs.find((item) => item.kind === 'files' && item.selectedPath === tab.selectedPath)
              ?? existing.tabs.find((item) => item.kind === 'files' && !item.selectedPath)
            : tab.kind === 'diff'
              ? existing.tabs.find((item) => item.kind === 'diff' && item.id === existing.activeTabId)
                ?? existing.tabs.find((item) => item.kind === 'diff')
              : tab.kind === 'subagentHistory'
                ? existing.tabs.find((item) => item.kind === 'subagentHistory')
                : tab.kind === 'background'
                  ? existing.tabs.find(
                      (item) => item.kind === 'background' && item.itemKey === tab.itemKey,
                    )
                  : undefined
        if (reusable) {
          return {
            ...prev,
            [effectiveSessionId]: {
              tabs: existing.tabs.map((item) => {
                if (item.id !== reusable.id) return item
                if (item.kind === 'diff' && tab.kind === 'diff') {
                  return { ...item, source: tab.source }
                }
                return { ...tab, id: reusable.id }
              }),
              activeTabId: reusable.id,
            },
          }
        }
        return {
          ...prev,
          [effectiveSessionId]: {
            tabs: [...existing.tabs, tab],
            activeTabId: tab.id,
          },
        }
      })
    },
    [effectiveSessionId, setRightPanelOpen, setRightPanelWidth],
  )

  const handleOpenFile = useCallback(
    (path: string) => {
      openRightPanelTab({
        id: `files-${crypto.randomUUID()}`,
        kind: 'files',
        selectedPath: path,
      })
    },
    [openRightPanelTab],
  )

  const handleOpenDiff = useCallback(
    (source: ReviewDiffSource) => {
      if (!canReview) return
      openRightPanelTab({
        id: `diff-${crypto.randomUUID()}`,
        kind: 'diff',
        source,
      })
    },
    [canReview, openRightPanelTab],
  )

  const handleOpenBackgroundWork = useCallback(
    (item: BackgroundWorkItem) => {
      openRightPanelTab({
        id: `bg-${crypto.randomUUID()}`,
        kind: 'background',
        itemKey: `${item.key.kind}:${item.key.providerId}`,
      })
    },
    [openRightPanelTab],
  )

  const openSubagentHistory = effectiveSessionId && supportsSubagentHistory(client)
    ? () => openRightPanelTab({
        id: 'subagent-history', kind: 'subagentHistory', sessionId: effectiveSessionId,
      })
    : undefined

  const handleOpenTranscriptLink = useCallback(
    (target: TranscriptLinkRoute) => {
      if (target.kind === 'projectFile' || target.kind === 'remoteFile') {
        handleOpenFile(target.path)
      }
    },
    [handleOpenFile],
  )

  const mruSessions = useMemo(
    () =>
      [...sessions].sort(
        (a, b) => (b.last_reply_at ?? b.updated_at) - (a.last_reply_at ?? a.updated_at),
      ),
    [sessions],
  )

  const anyModalOpen = paletteOpen || addProjectOpen || commitDialogOpen

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      const mod = event.metaKey || event.ctrlKey
      const key = event.key.toLowerCase()

      if (switcherOpen) {
        const count = Math.min(10, mruSessions.length)
        if (event.key === 'Escape') {
          event.preventDefault()
          setSwitcherOpen(false)
          setSwitcherIndex(0)
          return
        }
        if (event.key === 'Enter') {
          event.preventDefault()
          const picked = mruSessions[switcherIndex]
          setSwitcherOpen(false)
          setSwitcherIndex(0)
          if (picked) handleSelectSession(picked.id)
          return
        }
        if (event.key === 'ArrowRight' || event.key === 'ArrowDown') {
          event.preventDefault()
          if (count > 0) setSwitcherIndex((prev) => (prev + 1) % count)
          return
        }
        if (event.key === 'ArrowLeft' || event.key === 'ArrowUp') {
          event.preventDefault()
          if (count > 0) setSwitcherIndex((prev) => (prev - 1 + count) % count)
          return
        }
        if (event.key === 'Home') {
          event.preventDefault()
          setSwitcherIndex(0)
          return
        }
        if (event.key === 'End' && count > 0) {
          event.preventDefault()
          setSwitcherIndex(count - 1)
          return
        }
      }

      if (event.ctrlKey && event.key === 'Tab' && !anyModalOpen) {
        event.preventDefault()
        if (mruSessions.length === 0) return
        const count = Math.min(10, mruSessions.length)
        if (!switcherOpen) {
          setSwitcherOpen(true)
          setSwitcherIndex(count > 1 ? 1 : 0)
        } else {
          setSwitcherIndex((prev) =>
            event.shiftKey ? (prev - 1 + count) % count : (prev + 1) % count,
          )
        }
        return
      }

      if (event.key === 'Escape' && !anyModalOpen && !mod) {
        if (router.route.kind === 'settings') {
          event.preventDefault()
          router.navigate({ kind: 'chat', sessionId: effectiveSessionId })
          window.setTimeout(() => composerRef.current?.focus(), 0)
          return
        }
        const activeTag = (document.activeElement as HTMLElement | null)?.tagName
        if (
          activeTag !== 'TEXTAREA' &&
          activeTag !== 'INPUT' &&
          activeSession &&
          (activeSession.status === 'connecting' ||
            activeSession.status === 'working' ||
            activeSession.status === 'waiting' ||
            activeSession.status === 'background')
        ) {
          const decision = pressEscapeStop(globalEscapeArmRef.current, activeSession.id, Date.now())
          if (decision.type === 'stop') {
            globalEscapeArmRef.current = null
            void runtime.cancel(activeSession.id).catch(() => {})
          } else {
            globalEscapeArmRef.current = decision.arm
          }
          return
        }
      }

      if (!mod) return

      if (key === 'k') {
        event.preventDefault()
        setPaletteMode('commands')
        setPaletteOpen((v) => !v)
        return
      }

      if (anyModalOpen) return

      if (key === ',') {
        event.preventDefault()
        router.navigate({
          kind: 'settings',
          page: 'general',
          sessionId: effectiveSessionId,
        })
      } else if (key === 'b' && event.shiftKey) {
        event.preventDefault()
        setRightPanelOpen((v) => !v)
      } else if (key === 'b') {
        event.preventDefault()
        setSidebarOpen((v) => !v)
      } else if (key === 'n') {
        event.preventDefault()
        handleNewTask()
      } else if (key === 'o') {
        event.preventDefault()
        setAddProjectOpen(true)
      } else if (key === 'l') {
        event.preventDefault()
        if (router.route.kind === 'settings') {
          router.navigate({ kind: 'chat', sessionId: effectiveSessionId })
        }
        window.setTimeout(() => composerRef.current?.focus(), 0)
      } else if (key === '/' && router.route.kind === 'chat') {
        const busy =
          activeSession &&
          (activeSession.status === 'connecting' ||
            activeSession.status === 'working' ||
            activeSession.status === 'waiting' ||
            activeSession.status === 'background')
        if (!busy) {
          event.preventDefault()
          setModelPickerOpen((v) => !v)
        }
      } else if (key === 'u' && router.route.kind === 'chat') {
        event.preventDefault()
        setUsageOpen((v) => !v)
      } else if (key === 'f' && router.route.kind === 'chat') {
        event.preventDefault()
        setFindOpen(true)
      } else if (key === '[') {
        event.preventDefault()
        router.goBack()
      } else if (key === ']') {
        event.preventDefault()
        router.goForward()
      }
    }

    const onKeyUp = (event: KeyboardEvent) => {
      if (event.key === 'Control' && switcherOpen) {
        const picked = mruSessions[switcherIndex]
        setSwitcherOpen(false)
        setSwitcherIndex(0)
        if (picked) handleSelectSession(picked.id)
      }
    }

    window.addEventListener('keydown', onKeyDown)
    window.addEventListener('keyup', onKeyUp)
    return () => {
      window.removeEventListener('keydown', onKeyDown)
      window.removeEventListener('keyup', onKeyUp)
    }
  }, [
    router,
    effectiveSessionId,
    activeSession,
    runtime,
    anyModalOpen,
    handleNewTask,
    switcherOpen,
    switcherIndex,
    mruSessions,
    handleSelectSession,
    setRightPanelOpen,
    setSidebarOpen,
  ])

  const sessionBgWork = activeSession ? (runtime.backgroundWork[activeSession.id] ?? []) : []
  const liveBgCount = sessionBgWork.filter((item) => isLiveBackgroundStatus(item.status)).length

  const activeDraftTarget = useMemo(() => {
    if (!activeSession) return null
    return isBlankDraft
      ? ({ type: 'newSession', projectId: activeSession.project_id } as const)
      : ({ type: 'session', sessionId: activeSession.id } as const)
  }, [activeSession, isBlankDraft])

  const activeDraftKey = activeDraftTarget ? composerDraftId(activeDraftTarget) : null
  const activeDraft = useMemo(() => {
    if (!activeDraftTarget || !activeDraftKey) return { text: '', attachments: [] }
    if (draftOverrides[activeDraftKey]) return draftOverrides[activeDraftKey]!
    const daemonDrafts = composerDraftsQuery.data ?? { sessions: {}, new_sessions: {} }
    const fromDaemon = composerDraftFor(daemonDrafts, activeDraftTarget)
    return { text: fromDaemon.text ?? '', attachments: fromDaemon.attachments ?? [] }
  }, [activeDraftTarget, activeDraftKey, draftOverrides, composerDraftsQuery.data])

  const updateDraft = useCallback(
    (target: ComposerDraftTarget, draft: DraftInput, observed = composerDraftsQuery.data) => {
      const key = composerDraftId(target)
      latestDrafts.current = { ...latestDrafts.current, [key]: draft }
      setDraftOverrides(latestDrafts.current)
      const writer = draftWriters.current.get(key)
        ?? new ComposerDraftWriter(target, observed)
      draftWriters.current.set(key, writer)
      if (!client || !config) {
        writer.failed = true
        return
      }
      const existingTimer = draftPersistTimers.current.get(key)
      if (existingTimer !== undefined) window.clearTimeout(existingTimer)
      const timer = window.setTimeout(() => {
        draftPersistTimers.current.delete(key)
        void queueDraftWrite(draftWrites.current, key, async () => {
          if (latestDrafts.current[key] !== draft) return
          const result = await writer.save(client, draft)
          if (result === 'conflict') toast.error(t('errors.draft_conflict'))
          const cacheKey = daemonKeys.composerDrafts(config.address)
          if (result === 'saved') await publishSavedDraft(queryClient, cacheKey, target, draft)
          if (writer.recovering) return
          if (result === 'conflict' || result === 'recovered') {
            void queryClient.invalidateQueries({ queryKey: cacheKey, exact: true })
          }
          const remaining = releaseSavedDraft(latestDrafts.current, key, draft)
          if (remaining === latestDrafts.current) return
          draftWriters.current.delete(key)
          latestDrafts.current = remaining
          setDraftOverrides(remaining)
        }).catch((error) => {
          toast.error(t('errors.save_draft', {
            error: error instanceof Error ? error.message : String(error),
          }))
        })
      }, 250)
      draftPersistTimers.current.set(key, timer)
    },
    [client, config, queryClient, composerDraftsQuery.data, t],
  )

  const retryDrafts = useEffectEvent(() => {
    for (const [key, writer] of draftWriters.current) {
      const draft = latestDrafts.current[key]
      if (writer.failed && draft && !draftPersistTimers.current.has(key)) {
        updateDraft(writer.target, draft)
      }
    }
  })
  useEffect(() => {
    if (client && phase === 'connected') retryDrafts()
  }, [phase, client])

  const updateActiveDraft = useCallback(
    (text: string, attachments: MessageAttachment[], edit?: DeferredDraftEdit) => {
      if (!activeDraftTarget) return
      const draft = { text, attachments }
      if (!edit) return updateDraft(activeDraftTarget, draft)
      const cacheKey = daemonKeys.composerDrafts(config?.address ?? 'disconnected')
      const cached = queryClient.getQueryData<ComposerDrafts>(cacheKey) ?? {}
      const merged = mergeDeferredDraft(latestDrafts.current, cached, activeDraftTarget, draft, edit)
      updateDraft(activeDraftTarget, merged, cached)
    },
    [activeDraftTarget, updateDraft, config?.address, queryClient],
  )

  const activeInvocation = useMemo<AgentInvocation | null>(() => {
    if (!activeSession) return null
    const binary =
      settings?.provider_binary_overrides?.[activeSession.provider] ??
      probes.data[activeSession.provider]?.path ??
      activeSession.provider
    return {
      provider: activeSession.provider,
      binary,
      model: activeSession.model ?? null,
      reasoning_effort: activeSession.reasoning_effort ?? null,
    }
  }, [activeSession, settings, probes.data])

  function openCommit(repository?: string, pushOnly = false) {
    if (!config || !activeCwd || !canReview || (!repository && !branchSnapshot)) return
    const panel = effectiveSessionId ? rightPanelBySession[effectiveSessionId] : undefined
    const tab = rightPanelOpen ? panel?.tabs.find((item) => item.id === panel.activeTabId) : undefined
    // Never fall back to a broad workspace commit while a checkout is
    // loading, gone, or no longer a valid target of the active review.
    if (tab?.kind === 'diff') {
      const overview = queryClient.getQueryData<WorkspaceRepositories | null>(
        daemonKeys.workspaceRepositories(config.address, activeCwd),
      )
      const selected = tab.workspace === activeCwd ? tab.repository : undefined
      if (overview !== null || selected || repository) {
        const row = reviewRepository(overview?.entries ?? [], activeCwd, selected)
        if (!row?.status || (repository && repository !== row.root)) {
          toast.error(t(overview === undefined ? 'diff.loading' : 'repositories.unavailable'))
          return
        }
        repository = row.root
      }
    }
    setCommitTarget({
      address: config.address,
      cwd: activeCwd,
      repository: repository ?? null,
      checkoutRoot: branchSnapshot?.repository ?? null,
      pushOnly,
      invocation: activeInvocation,
    })
  }

  const isRunning = Boolean(
    activeSession &&
      (activeSession.status === 'connecting' ||
        activeSession.status === 'working' ||
        activeSession.status === 'waiting' ||
        activeSession.status === 'background'),
  )

  const showEmptyTranscript =
    !activeSession ||
    (activeSession.detail_loaded !== false &&
      activeSession.messages.length === 0 &&
      activeSession.turns.length === 0)

  async function handleResumeProviderSession(summary: ProviderSessionSummary) {
    if (!client || !config) return
    try {
      const existing = sessions.find(
        (s) =>
          s.provider_cursor &&
          s.provider_cursor.provider === summary.cursor.provider &&
          providerCursorId(s.provider_cursor) === providerCursorId(summary.cursor),
      )
      if (existing) {
        handleSelectSession(existing.id)
        return
      }
      const history = await loadProviderSessionHistory(client, summary)
      const projectCandidate = createProject(summary.cwd)
      const { project, taskState } = await persistProject(client, projectCandidate)
      queryClient.setQueryData<TaskState>(daemonKeys.taskState(config.address), taskState)
      const resumed = createResumedSession(project.id, summary, history)
      const saved = await runtime.saveSession(resumed, project)
      handleSelectSession(saved.id)
      toast.success(`Resumed ${displayTitle(saved)}`)
    } catch (cause) {
      toast.error(cause instanceof Error ? cause.message : String(cause))
    }
  }

  return (
    <div {...stylex.props(styles.shell)}>
      {sidebarOpen ? (
        <>
          <Sidebar
            width={clampedWidths.sidebar}
            mode={isSettingsRoute && settingsPage !== 'usage' && settingsPage !== 'quota' ? 'settings' : 'workspace'}
            activeSettingsPage={settingsPage}
            projects={projects}
            sessions={sessions}
            projectlessRoot={projectlessRoot}
            providersRefreshing={detections.isFetching}
            selectedSessionId={isChatRoute ? (activeSession?.id ?? null) : null}
            settings={settings}
            providerInstalled={providerInstalled}
            canGoBack={router.canGoBack}
            canGoForward={router.canGoForward}
            onToggleSidebar={() => setSidebarOpen(false)}
            onGoBack={router.goBack}
            onGoForward={router.goForward}
            onOpenCommandPalette={() => {
              setPaletteMode('commands')
              setPaletteOpen(true)
            }}
            onNewTask={handleNewTask}
            onCreateProjectless={() => void handleCreateProjectless()}
            onSelectSession={handleSelectSession}
            onRenameSession={(id, title) => {
              const target = sessions.find((s) => s.id === id)
              if (!target) return
              void runtime.saveSession({ id, title }).catch((error) => toast.error(error instanceof Error ? error.message : String(error)))
              const liveRuntime = runtime.runtimes[id]
              if (client && liveRuntime) {
                void renameSessionRuntime(client, id, liveRuntime.runtimeId, title).catch(() => {})
              }
            }}
            onDeleteSession={(id) => {
              if (!client || !config) return
              if (runtime.responseForks[id] !== undefined) {
                toast.error(t('errors.task_already_forking'))
                return
              }
              const target = sessions.find((s) => s.id === id)
              const prevProjects = projects
              void removeSession(client, id)
                .then((nextState) => {
                  queryClient.setQueryData(daemonKeys.taskState(config.address), nextState)
                  stripSessionFromHistory(id)
                  setRightPanelBySession((prev) => {
                    if (!(id in prev)) return prev
                    const next = { ...prev }
                    delete next[id]
                    return next
                  })
                  if (activeSession?.id === id && target) {
                    const dest = taskRemovalDestination(
                      prevProjects,
                      nextState.projects,
                      nextState.sessions,
                      target,
                    )
                    if (dest.kind === 'session') {
                      setDraftSession(null)
                      router.navigate({ kind: 'chat', sessionId: dest.sessionId }, { replace: true })
                    } else if (dest.kind === 'newTask') {
                      const fresh = buildFreshDraftSession(dest.project.id)
                      setDraftSession(fresh)
                      router.navigate({ kind: 'chat', sessionId: fresh.id }, { replace: true })
                    } else if (dest.kind === 'projectless') {
                      void handleCreateProjectless()
                    } else {
                      setDraftSession(null)
                      router.navigate({ kind: 'chat', sessionId: null }, { replace: true })
                    }
                  }
                })
                .catch((cause) =>
                  toast.error(cause instanceof Error ? cause.message : String(cause)),
                )
            }}
            onAddProject={() => setAddProjectOpen(true)}
            onOpenSettings={(page) =>
              router.navigate({ kind: 'settings', page, sessionId: effectiveSessionId })
            }
            onBackFromSettings={() => {
              router.navigate({ kind: 'chat', sessionId: effectiveSessionId })
              window.setTimeout(() => composerRef.current?.focus(), 0)
            }}
            onRefreshProviders={() =>
              void queryClient.invalidateQueries({
                queryKey: daemonKeys.providers(config?.address ?? 'disconnected'),
              })
            }
          />
          <PanelResizeHandle
            side="left"
            value={sidebarWidth}
            min={216}
            max={420}
            label={t('sidebar.resize')}
            onChange={setSidebarWidth}
          />
        </>
      ) : null}

      <main {...stylex.props(styles.mainSlot)}>
        <header {...stylex.props(styles.titlebar)}>
          <div {...stylex.props(styles.titlebarLeft)}>
            {!sidebarOpen ? (
              <>
                <IconButton
                  icon="panelLeft"
                  size="md"
                  aria-label={t('shortcuts.toggle_sidebar')}
                  onClick={() => setSidebarOpen(true)}
                />
                <IconButton
                  icon="arrowLeft"
                  size="md"
                  disabled={!router.canGoBack}
                  aria-label={t('actions.back')}
                  onClick={router.goBack}
                />
                <IconButton
                  icon="arrowRight"
                  size="md"
                  disabled={!router.canGoForward}
                  aria-label={t('actions.forward')}
                  onClick={router.goForward}
                />
                <IconButton
                  icon="search"
                  size="md"
                  aria-label={t('palette.open')}
                  onClick={() => {
                    setPaletteMode('commands')
                    setPaletteOpen(true)
                  }}
                />
              </>
            ) : null}
            <span {...stylex.props(styles.titleText)}>
              {isSettingsRoute && settingsPage
                ? settingsPageTitle
                : activeSession
                  ? displayTitle(activeSession)
                  : t('session.new_task')}
            </span>
          </div>

          {isChatRoute ? (
            <div {...stylex.props(styles.titlebarRight)}>
              {canReview ? (
                <HintTooltip label={t('right_panel.diff')}>
                  <IconButton
                    icon="fileDiff"
                    size="md"
                    aria-label={t('right_panel.diff')}
                    onClick={() => handleOpenDiff('uncommitted')}
                  />
                </HintTooltip>
              ) : null}

              {activeSession ? (
                <FloatingPopover
                  align="end"
                  xstyle={styles.envPopover}
                  trigger={
                    <span style={{ position: 'relative', display: 'inline-flex' }}>
                      <IconButton
                        icon="info"
                        size="md"
                        aria-label={t('header.environment')}
                      />
                      {liveBgCount > 0 ? (
                        <span
                          style={{
                            position: 'absolute',
                            top: 4,
                            right: 4,
                            pointerEvents: 'none',
                          }}
                        >
                          <PulseDot />
                        </span>
                      ) : null}
                    </span>
                  }
                >
                  <div {...stylex.props(styles.envRow)}>
                    <span>{t('environment.task_id')}</span>
                    <span style={{ display: 'inline-flex', alignItems: 'center', gap: 4, minWidth: 0 }}>
                      <span {...stylex.props(styles.envMono)}>{activeSession.id}</span>
                      <IconButton
                        icon="copy"
                        size="xs"
                        aria-label={t('actions.copy')}
                        onClick={() => {
                          void copyText(activeSession.id)
                          toast.success(t('common.copied'))
                        }}
                      />
                    </span>
                  </div>
                  {activeSession.provider_cursor ? (
                    <div {...stylex.props(styles.envRow)}>
                      <span>{t('environment.agent_cli_thread_id')}</span>
                      <span style={{ display: 'inline-flex', alignItems: 'center', gap: 4, minWidth: 0 }}>
                        <span {...stylex.props(styles.envMono)}>
                          {providerCursorId(activeSession.provider_cursor)}
                        </span>
                        <IconButton
                          icon="copy"
                          size="xs"
                          aria-label={t('actions.copy')}
                          onClick={() => {
                            void copyText(providerCursorId(activeSession.provider_cursor!))
                            toast.success(t('common.copied'))
                          }}
                        />
                      </span>
                    </div>
                  ) : null}
                  {branchSnapshot ? (
                    <div style={{ display: 'flex', gap: 6 }}>
                      <Button
                        variant="secondary"
                        size="sm"
                        onClick={() => openCommit()}
                      >
                        <LauncherIcon name="gitCommitHorizontal" size="xs" />
                        <span>{t('commit.action')}</span>
                      </Button>
                      <Button
                        variant="secondary"
                        size="sm"
                        onClick={() => handleOpenDiff('branch')}
                      >
                        <LauncherIcon name="gitBranch" size="xs" />
                        <span>{t('diff.source_branch')}</span>
                      </Button>
                    </div>
                  ) : null}
                  {openSubagentHistory ? (
                    <Button size="sm" variant="secondary" onClick={openSubagentHistory}>
                      <LauncherIcon name="bot" size="xs" />
                      {t('background.history')}
                    </Button>
                  ) : null}
                  {sessionBgWork.length > 0 ? (
                    <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
                      <span style={{ fontSize: 11, fontWeight: 600, opacity: 0.7 }}>
                        {t('background.title')}
                        {liveBgCount > 0 ? ` (${liveBgCount})` : ''}
                      </span>
                      {sessionBgWork.map((item) => {
                        const itemLive = isLiveBackgroundStatus(item.status)
                        return (
                          <div
                            key={`${item.key.kind}:${item.key.providerId}`}
                            style={{ display: 'flex', alignItems: 'center', gap: 4 }}
                          >
                            <button
                              type="button"
                              onClick={() => handleOpenBackgroundWork(item)}
                              {...stylex.props(styles.bgItemRow)}
                              style={{ flex: 1, minWidth: 0 }}
                            >
                              <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, minWidth: 0 }}>
                                {itemLive ? (
                                  <PulseDot />
                                ) : (
                                  <LauncherIcon
                                    name={item.key.kind === 'subagent' ? 'sparkle' : 'terminalSquare'}
                                    size="xs"
                                  />
                                )}
                                <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                                  {item.title}
                                </span>
                              </span>
                              <span style={{ fontSize: 11, opacity: 0.65, flexShrink: 0 }}>
                                {t(backgroundStatusKey(item.status))}
                              </span>
                            </button>
                            {canStopBackgroundWork(item) ? (
                              <IconButton
                                icon="stop"
                                size="xs"
                                aria-label={t('background.stop')}
                                onClick={() => void runtime.stopBackgroundWork(activeSession.id, item)}
                              />
                            ) : null}
                          </div>
                        )
                      })}
                    </div>
                  ) : null}
                </FloatingPopover>
              ) : null}

              {!rightPanelOpen && activeCwd ? (
                <HintTooltip label={t('shortcuts.toggle_right_panel')} shortcut="mod+shift+b">
                  <IconButton
                    icon="panelRight"
                    size="md"
                    aria-label={t('shortcuts.toggle_right_panel')}
                    onClick={() => setRightPanelOpen(true)}
                  />
                </HintTooltip>
              ) : null}
            </div>
          ) : null}
        </header>

        <div
          {...stylex.props(styles.mainBodyInset, !sidebarOpen && styles.mainBodyLeftInset)}
        >
          {isSettingsRoute && settingsPage ? (
            isProviderTwoCard ? (
              <SettingsView
                page={settingsPage}
                settings={settings}
                projects={projects}
                activeProjectRoot={activeProject?.path ?? null}
                onSelectPage={(page) =>
                  router.navigate({ kind: 'settings', page, sessionId: effectiveSessionId })
                }
              />
            ) : (
              <div {...stylex.props(styles.floatingCard)}>
                <SettingsView
                  page={settingsPage}
                  settings={settings}
                  projects={projects}
                  activeProjectRoot={activeProject?.path ?? null}
                  onSelectPage={(page) =>
                    router.navigate({ kind: 'settings', page, sessionId: effectiveSessionId })
                  }
                />
              </div>
            )
          ) : (
            <div {...stylex.props(styles.floatingCard)}>
              {!activeProject ? (
                <div {...stylex.props(styles.emptyCanvas)}>
                  <LauncherIcon name="sparkle" size="xl" />
                  <h1 {...stylex.props(styles.emptyHeading)}>{t('empty.welcome_title')}</h1>
                  <p {...stylex.props(styles.emptyDesc)}>{t('empty.welcome_desc')}</p>
                  <div style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
                    <Button
                      variant="primary"
                      size="lg"
                      pill
                      onClick={() => setAddProjectOpen(true)}
                    >
                      {t('empty.open_project')}
                    </Button>
                    <Button
                      variant="ghost"
                      size="md"
                      pill
                      onClick={() => void handleCreateProjectless()}
                    >
                      {t('project.none')}
                    </Button>
                  </div>
                </div>
              ) : (
                <>
                  {showEmptyTranscript || !activeSession ? (
                    <div {...stylex.props(styles.emptyCanvas)}>
                      <LauncherIcon name="sparkle" size="xl" />
                      <h1 {...stylex.props(styles.emptyHeading)}>
                        {isProjectlessProject(activeProject, projectlessRoot) ? (
                          t('onboarding.what_should_we_build')
                        ) : (
                          <>
                            {t('onboarding.what_should_we_build_in')}
                            {projectDisplayName(activeProject, t('project.none'), projectlessRoot)}
                            {t('onboarding.question_mark')}
                          </>
                        )}
                      </h1>
                    </div>
                  ) : (
                    <Transcript
                      key={activeSession.id}
                      session={activeSession}
                      cwd={activeCwd}
                      backgroundWork={sessionBgWork}
                      findOpen={findOpen}
                      onCloseFind={() => setFindOpen(false)}
                      onOpenLink={handleOpenTranscriptLink}
                      onOpenFile={handleOpenFile}
                      onOpenBackgroundWork={handleOpenBackgroundWork}
                      onCopyToComposer={(text) => {
                        updateActiveDraft(text, activeDraft.attachments)
                        composerRef.current?.focus()
                      }}
                      onForkFromResponse={async (turnCount) => {
                        const forked = await runtime.forkSessionFromResponse(
                          activeSession,
                          turnCount,
                        )
                        handleSelectSession(forked.id)
                      }}
                    />
                  )}

                  {activeSession && activeCwd ? (
                    <Composer
                      session={activeSession}
                      project={activeProject}
                      projects={projects}
                      projectlessRoot={projectlessRoot}
                      cwd={activeCwd}
                      git={git}
                      settings={settings}
                      probes={probes.data}
                      draftText={activeDraft.text}
                      draftAttachments={activeDraft.attachments}
                      isRunning={isRunning}
                      hasUnsavedFiles={hasUnsavedFiles}
                      supportsSteer={Boolean(runtime.runtimes[activeSession.id]?.supportsSteer)}
                      permission={runtime.permissions[activeSession.id]}
                      userInput={runtime.userInputs[activeSession.id]}
                      modelPickerOpen={modelPickerOpen}
                      usageOpen={usageOpen}
                      textareaRef={composerRef}
                      onDraftChange={updateActiveDraft}
                      onModelPickerOpenChange={setModelPickerOpen}
                      onUsageOpenChange={setUsageOpen}
                      onSubmit={async (prompt, attachments, providerPromptOverride) => {
                        const storage = browserComposerPreferenceStorage()
                        const nextPrefs = rememberComposerSession(
                          readComposerPreferences(storage, daemonAddress),
                          activeSession,
                        )
                        writeComposerPreferences(storage, daemonAddress, nextPrefs)
                        await runtime.sendPrompt(
                          activeSession,
                          prompt,
                          attachments,
                          providerPromptOverride,
                        )
                      }}
                      onSteer={async (prompt, attachments, providerPromptOverride, queuedMessage) => {
                        await runtime.steerPrompt(
                          activeSession,
                          prompt,
                          attachments,
                          providerPromptOverride,
                          queuedMessage,
                        )
                      }}
                      onCancel={() => runtime.cancel(activeSession.id)}
                      onRemoveQueued={(msgId) =>
                        runtime.removeQueuedMessage(activeSession.id, msgId)
                      }
                      onUpdateSession={(patch) => {
                        const updated = { ...activeSession, ...patch }
                        const storage = browserComposerPreferenceStorage()
                        const nextPrefs = rememberComposerSession(
                          readComposerPreferences(storage, daemonAddress),
                          updated,
                        )
                        writeComposerPreferences(storage, daemonAddress, nextPrefs)
                        if (isBlankDraft) {
                          setDraftSession(updated)
                        } else {
                          void runtime.saveSession(updated)
                        }
                      }}
                      onSelectProject={(projectId) => {
                        if (activeSession.messages.length === 0) {
                          const updated = { ...activeSession, project_id: projectId }
                          if (projectId !== activeSession.project_id && updated.workspace?.kind === 'newWorktree') {
                            updated.workspace = { kind: 'newWorktree' }
                          }
                          if (isBlankDraft) setDraftSession(updated)
                          else void runtime.saveSession(updated)
                        } else {
                          handleNewTask(projectId)
                        }
                      }}
                      onAddProject={() => setAddProjectOpen(true)}
                      onCreateProjectless={() => void handleCreateProjectless()}
                      onGoalOperation={(op) => runtime.sendGoalOperation(activeSession, op)}
                      onRespondPermission={(reqId, optId) =>
                        runtime.respond(activeSession.id, reqId, optId)
                      }
                      onRespondUserInput={(reqId, answers) =>
                        runtime.respondUserInput(activeSession.id, reqId, answers)
                      }
                      onOpenResumePicker={() => {
                        setPaletteMode('resume')
                        setPaletteOpen(true)
                      }}
                      onLocalSlashCommand={(name, arg) => {
                        if (name === 'new' || name === 'clear') {
                          handleNewTask()
                          return true
                        }
                        if (name === 'model') {
                          if (!isRunning) setModelPickerOpen(true)
                          return true
                        }
                        if (name === 'diff') {
                          handleOpenDiff('uncommitted')
                          return true
                        }
                        if (name === 'files') {
                          openRightPanelTab({
                            id: `files-${crypto.randomUUID()}`,
                            kind: 'files',
                            selectedPath: null,
                          })
                          return true
                        }
                        if (name === 'terminal') {
                          if (activeCwd) openRightPanelTab(terminalTab(activeCwd, t('right_panel.terminal')))
                          return true
                        }
                        if (name === 'commit') {
                          openCommit()
                          return true
                        }
                        if (name === 'usage') {
                          router.navigate({
                            kind: 'settings',
                            page: 'usage',
                            sessionId: effectiveSessionId,
                          })
                          return true
                        }
                        if (name === 'quota') {
                          router.navigate({
                            kind: 'settings',
                            page: 'quota',
                            sessionId: effectiveSessionId,
                          })
                          return true
                        }
                        if (name === 'settings') {
                          router.navigate({
                            kind: 'settings',
                            page: 'general',
                            sessionId: effectiveSessionId,
                          })
                          return true
                        }
                        if (name === 'rename' && arg && !isBlankDraft) {
                          void runtime.saveSession({ id: activeSession.id, title: arg }).catch((error) => toast.error(error instanceof Error ? error.message : String(error)))
                          return true
                        }
                        return false
                      }}
                    />
                  ) : null}
                </>
              )}
            </div>
          )}
        </div>
      </main>

      {isChatRoute && rightPanelOpen && effectiveSessionId && activeCwd ? (
        <PanelResizeHandle
          side="right"
          value={clampedWidths.rightPanel}
          min={280}
          max={1000}
          label={t('right_panel.resize')}
          onChange={setRightPanelWidth}
        />
      ) : null}

      {(() => {
        const panelSessionIds = new Set(Object.keys(rightPanelBySession))
        if (isChatRoute && rightPanelOpen && effectiveSessionId && activeCwd) {
          panelSessionIds.add(effectiveSessionId)
        }
        return Array.from(panelSessionIds).map((sid) => {
          const panelState = rightPanelBySession[sid] ?? { tabs: [], activeTabId: null }
          const visible = isChatRoute && rightPanelOpen && sid === effectiveSessionId
          const targetSession =
            sid === activeSession?.id
              ? activeSession
              : (sessions.find((s) => s.id === sid) ?? null)
          const targetProject = targetSession
            ? projects.find((p) => p.id === targetSession.project_id)
            : activeProject
          const panelCwd =
            targetSession && targetProject
              ? sessionCwd(targetSession, targetProject)
              : activeCwd
          if (!panelCwd) return null
          return (
            <div
              key={sid}
              style={{
                display: visible ? 'flex' : 'none',
                height: '100%',
                flexShrink: 0,
              }}
            >
              <RightPanel
                key={config?.address}
                width={clampedWidths.rightPanel || rightPanelWidth}
                cwd={panelCwd}
                active={visible}
                canReview={!visible || (canReview && panelCwd === activeCwd)}
                onPublish={(root, pushOnly) => {
                  if (visible && panelCwd === activeCwd) openCommit(root, pushOnly)
                }}
                tabs={panelState.tabs}
                activeTabId={panelState.activeTabId}
                backgroundWork={runtime.backgroundWork[sid] ?? []}
                onOpenSubagentHistory={visible ? openSubagentHistory : undefined}
                onSelectTab={(tabId) =>
                  setRightPanelBySession((prev) => ({
                    ...prev,
                    [sid]: {
                      tabs: prev[sid]?.tabs ?? [],
                      activeTabId: tabId,
                    },
                  }))
                }
                onCloseTab={(tabId) => {
                  let remainingCount = 0
                  setRightPanelBySession((prev) => {
                    const prevState = prev[sid] ?? { tabs: [], activeTabId: null }
                    const closedIdx = prevState.tabs.findIndex((tab) => tab.id === tabId)
                    const list = prevState.tabs.filter((tab) => tab.id !== tabId)
                    remainingCount = list.length
                    const nextActiveId =
                      prevState.activeTabId === tabId
                        ? (list[Math.min(closedIdx, list.length - 1)]?.id ?? null)
                        : prevState.activeTabId
                    return {
                      ...prev,
                      [sid]: {
                        tabs: list,
                        activeTabId: nextActiveId,
                      },
                    }
                  })
                  if (remainingCount === 0 && sid === effectiveSessionId) {
                    setRightPanelOpen(false)
                    window.setTimeout(() => composerRef.current?.focus(), 0)
                  }
                }}
                openTerminalIds={openTerminalIds}
                onAddTab={(kind, shell) => {
                  const bgItems = runtime.backgroundWork[sid] ?? []
                  const firstBg = bgItems[0]
                  const newTab: RightPanelTab =
                    kind === 'files'
                      ? { id: `files-${crypto.randomUUID()}`, kind: 'files', selectedPath: null }
                      : kind === 'diff'
                        ? { id: `diff-${crypto.randomUUID()}`, kind: 'diff', source: 'uncommitted' }
                        : kind === 'background'
                          ? {
                              id: `bg-${crypto.randomUUID()}`,
                              kind: 'background',
                              itemKey: firstBg
                                ? `${firstBg.key.kind}:${firstBg.key.providerId}`
                                : '',
                            }
                          : terminalTab(panelCwd, t('right_panel.terminal'), shell)
                  setRightPanelBySession((prev) => {
                    const existing = prev[sid]?.tabs ?? []
                    return {
                      ...prev,
                      [sid]: { tabs: [...existing, newTab], activeTabId: newTab.id },
                    }
                  })
                }}
                onOpenFile={(filePath, currentDirty) => {
                  setRightPanelBySession((prev) => {
                    const currentState = prev[sid] ?? { tabs: [], activeTabId: null }
                    const shaped = currentState.tabs.map((tab) => ({
                      ...tab,
                      surface: tab.kind,
                      selectedFile: tab.kind === 'files' ? tab.selectedPath : null,
                      dirty: tab.id === currentState.activeTabId ? currentDirty : false,
                    }))
                    const next = openFileInPanel(
                      { tabs: shaped, activeId: currentState.activeTabId },
                      filePath,
                      currentState.activeTabId ?? undefined,
                      () => ({
                        id: `files-${crypto.randomUUID()}`,
                        kind: 'files' as const,
                        selectedPath: filePath,
                        surface: 'files' as const,
                        selectedFile: filePath,
                        dirty: false,
                      }),
                    )
                    return {
                      ...prev,
                      [sid]: {
                        tabs: next.tabs.map((tab): RightPanelTab =>
                          tab.kind === 'files'
                            ? { id: tab.id, kind: 'files', selectedPath: tab.selectedFile ?? null }
                            : tab,
                        ),
                        activeTabId: next.activeId,
                      },
                    }
                  })
                }}
                onUpdateTab={(tabId, patch) =>
                  setRightPanelBySession((prev) => ({
                    ...prev,
                    [sid]: {
                      tabs: (prev[sid]?.tabs ?? []).map((tab) =>
                        tab.id === tabId ? ({ ...tab, ...patch } as RightPanelTab) : tab,
                      ),
                      activeTabId: prev[sid]?.activeTabId ?? tabId,
                    },
                  }))
                }
                onStopBackgroundWork={(item) => runtime.stopBackgroundWork(sid, item)}
                onClosePanel={() => setRightPanelOpen(false)}
              />
            </div>
          )
        })
      })()}

      <CommandPalette
        open={paletteOpen}
        initialMode={paletteMode}
        onOpenChange={setPaletteOpen}
        sessions={sessions}
        projects={projects}
        activeProvider={activeSession?.provider ?? defaultProvider}
        onNewTask={() => handleNewTask()}
        onSelectSession={handleSelectSession}
        onOpenProjectPicker={() => setAddProjectOpen(true)}
        onOpenSettings={(page) =>
          router.navigate({ kind: 'settings', page, sessionId: effectiveSessionId })
        }
        onToggleSidebar={() => setSidebarOpen((v) => !v)}
        onToggleRightPanel={() => setRightPanelOpen((v) => !v)}
        onFocusComposer={() => composerRef.current?.focus()}
        onResumeProviderSession={handleResumeProviderSession}
      />

      <TaskSwitcher
        open={switcherOpen}
        sessions={mruSessions}
        projects={projects}
        selectedIndex={switcherIndex}
        onPick={(id) => {
          setSwitcherOpen(false)
          handleSelectSession(id)
        }}
        onClose={() => setSwitcherOpen(false)}
      />

      <DaemonFilePicker
        open={addProjectOpen}
        onOpenChange={setAddProjectOpen}
        mode="directory"
        workspacePath={activeProject?.path ?? null}
        onSelect={(path) => void handleAddProjectPath(path)}
      />

      {commitDialogOpen && commitTarget ? (
        <CommitDialog
          open
          onOpenChange={(open) => { if (!open) setCommitTarget(null) }}
          cwd={commitTarget.cwd}
          repository={commitTarget.repository}
          checkoutRoot={commitTarget.checkoutRoot}
          pushOnly={commitTarget.pushOnly}
          invocation={commitTarget.invocation}
          onCompleted={() => {
            void invalidateGitQueries(
              queryClient, commitTarget.address, commitTarget.cwd, false,
              commitTarget.repository ?? commitTarget.checkoutRoot,
            )
          }}
        />
      ) : null}
    </div>
  )
}
