import * as stylex from '@stylexjs/stylex'
import type {
  AgentSession,
  Project,
  ProviderKind,
  ProviderSessionSummary,
  SessionMessageMatch,
} from '@launcher/client'
import { fuzzyScore } from '@launcher/client/fuzzy-search'
import { toast } from '@ui-sdk/react/toast'
import { useEffect, useMemo, useRef, useState, type KeyboardEvent } from 'react'
import {
  displayTitle,
  listProviderSessions,
  providerCursorId,
  searchSessionMessages,
} from '@/lib/daemon-api'
import { useDaemon } from '@/lib/daemon-context'
import { useI18n } from '@/lib/i18n'
import type { SettingsPageId } from '@/lib/router'
import { formatTimeAgo } from '@/lib/sidebar-presentation'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { LauncherIcon, ProviderIcon, PROVIDERS, type LauncherIconName } from './launcher-icon'
import { ModalDialog } from './primitives'

const styles = stylex.create({
  dialog: {
    height: 'min(440px, calc(100dvh - 48px))',
  },
  searchWrap: {
    height: 46,
    paddingInline: 14,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    gap: 10,
    flexShrink: 0,
  },
  input: {
    flex: 1,
    borderWidth: 0,
    backgroundColor: 'transparent',
    color: colors.text,
    fontSize: fonts.headline,
    outline: 'none',
    '::placeholder': {
      color: colors.textGhost,
    },
  },
  list: {
    flex: 1,
    minHeight: 0,
    overflowY: 'auto',
    padding: 6,
    display: 'flex',
    flexDirection: 'column',
    gap: 2,
  },
  section: {
    paddingTop: 8,
    paddingBottom: 4,
    paddingInline: 8,
    fontSize: fonts.caption,
    fontWeight: 600,
    color: colors.textTertiary,
    textTransform: 'uppercase',
    letterSpacing: '0.04em',
  },
  row: {
    minHeight: 34,
    paddingBlock: 6,
    paddingInline: 10,
    borderRadius: radii.sm,
    display: 'flex',
    alignItems: 'center',
    gap: 10,
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
    },
    color: colors.text,
    cursor: 'pointer',
    width: '100%',
    textAlign: 'left',
    transitionProperty: 'background-color',
    transitionDuration: '100ms',
  },
  rowActive: {
    backgroundColor: colors.overlayStrong,
  },
  rowMain: {
    flex: 1,
    minWidth: 0,
    display: 'flex',
    flexDirection: 'column',
    gap: 1,
  },
  rowTitle: {
    fontSize: fonts.body,
    lineHeight: fonts.bodyLine,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  rowSub: {
    fontSize: fonts.caption,
    lineHeight: fonts.captionLine,
    color: colors.textTertiary,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  shortcut: {
    fontSize: fonts.caption,
    color: colors.textTertiary,
    fontFamily: fonts.mono,
    flexShrink: 0,
  },
  empty: {
    padding: 28,
    textAlign: 'center',
    fontSize: fonts.subhead,
    color: colors.textGhost,
  },
})

interface PaletteEntry {
  id: string
  group: string
  title: string
  subtitle?: string
  icon?: LauncherIconName
  provider?: ProviderKind
  shortcut?: string
  onSelect: () => void
}

export function CommandPalette(props: CommandPaletteProps) {
  return (
    <ModalDialog
      open={props.open}
      onOpenChange={props.onOpenChange}
      size="wide"
      xstyle={styles.dialog}
    >
      {props.open ? <CommandPaletteBody {...props} /> : null}
    </ModalDialog>
  )
}

interface CommandPaletteProps {
  open: boolean
  initialMode?: 'commands' | 'resume'
  onOpenChange: (open: boolean) => void
  sessions: AgentSession[]
  projects: Project[]
  activeProvider: ProviderKind
  onNewTask: () => void
  onSelectSession: (sessionId: string) => void
  onOpenProjectPicker: () => void
  onOpenSettings: (page: SettingsPageId) => void
  onToggleSidebar: () => void
  onToggleRightPanel: () => void
  onFocusComposer: () => void
  onResumeProviderSession: (summary: ProviderSessionSummary) => Promise<void>
}

function CommandPaletteBody({
  initialMode = 'commands',
  onOpenChange,
  sessions,
  projects,
  activeProvider,
  onNewTask,
  onSelectSession,
  onOpenProjectPicker,
  onOpenSettings,
  onToggleSidebar,
  onToggleRightPanel,
  onFocusComposer,
  onResumeProviderSession,
}: CommandPaletteProps) {
  const { t } = useI18n()
  const { client } = useDaemon()
  const origin = client?.generation
  const [openedAtSeconds] = useState(() => Math.floor(Date.now() / 1_000))
  const [mode, setMode] = useState<'commands' | 'resume'>(initialMode)
  const [resumeProvider, setResumeProvider] = useState<ProviderKind>(activeProvider)
  const [query, setQuery] = useState('')
  const [activeIndex, setActiveIndex] = useState(0)
  const [messageSearch, setMessageSearch] = useState<{
    source?: typeof client
    origin?: number
    query: string
    matches: SessionMessageMatch[]
  }>({ query: '', matches: [] })
  const [resumeState, setResumeState] = useState<{
    source: typeof client
    origin?: number
    provider: ProviderKind
    items: ProviderSessionSummary[]
  } | null>(null)
  const inputRef = useRef<HTMLInputElement>(null)

  const trimmedQuery = query.trim()
  const messageMatches = useMemo(
    () =>
      mode === 'commands' && messageSearch.source === client && messageSearch.origin === origin && trimmedQuery.length >= 2 && messageSearch.query === trimmedQuery
        ? messageSearch.matches
        : [],
    [mode, trimmedQuery, messageSearch, client, origin],
  )
  const resumeSessions = useMemo(
    () => (resumeState && resumeState.source === client && resumeState.origin === origin && resumeState.provider === resumeProvider ? resumeState.items : []),
    [resumeState, resumeProvider, client, origin],
  )
  const loadingResume =
    mode === 'resume' && Boolean(client) && resumeState?.provider !== resumeProvider

  useEffect(() => {
    const timer = window.setTimeout(() => inputRef.current?.focus(), 0)
    return () => window.clearTimeout(timer)
  }, [])

  useEffect(() => {
    if (mode !== 'commands' || !client || trimmedQuery.length < 2) return
    let cancelled = false
    const timer = window.setTimeout(() => {
      void searchSessionMessages(client, trimmedQuery, 20)
        .then((matches) => {
          if (!cancelled) setMessageSearch({ source: client, origin, query: trimmedQuery, matches })
        })
        .catch(() => {
          if (!cancelled) setMessageSearch({ source: client, origin, query: trimmedQuery, matches: [] })
        })
    }, 90)
    return () => {
      cancelled = true
      window.clearTimeout(timer)
    }
  }, [mode, trimmedQuery, client, origin])

  useEffect(() => {
    if (mode !== 'resume' || !client) return
    let cancelled = false
    void listProviderSessions(client, resumeProvider, 150)
      .then((items) => {
        if (!cancelled) setResumeState({ source: client, origin, provider: resumeProvider, items })
      })
      .catch((cause) => {
        if (!cancelled) {
          setResumeState({ source: client, origin, provider: resumeProvider, items: [] })
          toast.error(cause instanceof Error ? cause.message : String(cause))
        }
      })
    return () => {
      cancelled = true
    }
  }, [mode, resumeProvider, client, origin])

  const projectNames = useMemo(
    () => new Map(projects.map((p) => [p.id, p.name])),
    [projects],
  )

  const entries = useMemo<PaletteEntry[]>(() => {
    const q = query.trim()
    const close = () => onOpenChange(false)

    if (mode === 'resume') {
      const importedKeys = new Set(
        sessions
          .filter((s) => s.provider_cursor)
          .map((s) => `${s.provider_cursor!.provider}:${providerCursorId(s.provider_cursor!)}`),
      )
      const providerRow: PaletteEntry[] = PROVIDERS.map((p) => ({
        id: `provider:${p.id}`,
        group: t('palette.provider'),
        title: p.name,
        provider: p.id,
        shortcut: p.id === resumeProvider ? '✓' : undefined,
        onSelect: () => setResumeProvider(p.id),
      }))
      const sessionRows: PaletteEntry[] = resumeSessions
        .filter((s) => !importedKeys.has(`${s.cursor.provider}:${providerCursorId(s.cursor)}`))
        .filter((s) => !q || fuzzyScore(q, `${s.title} ${s.cwd}`) !== null)
        .slice(0, 60)
        .map((summary) => ({
          id: `resume:${summary.cwd}:${summary.updated_at}:${summary.title}`,
          group: t('palette.resume_sessions'),
          title: summary.title || summary.cwd,
          subtitle: `${summary.cwd} · ${formatTimeAgo(Math.max(0, openedAtSeconds - summary.updated_at))}`,
          provider: summary.cursor.provider,
          onSelect: () => {
            close()
            void onResumeProviderSession(summary)
          },
        }))
      return q ? sessionRows : [...sessionRows, ...providerRow]
    }

    const commandList: PaletteEntry[] = [
      {
        id: 'cmd:new-task',
        group: t('palette.commands'),
        title: t('sidebar.new_task'),
        icon: 'compose',
        shortcut: '⌘N',
        onSelect: () => {
          close()
          onNewTask()
        },
      },
      {
        id: 'cmd:resume',
        group: t('palette.commands'),
        title: t('palette.resume_cli'),
        icon: 'rewind',
        onSelect: () => {
          setMode('resume')
          setQuery('')
          setActiveIndex(0)
        },
      },
      {
        id: 'cmd:open-project',
        group: t('palette.commands'),
        title: t('sidebar.add_project'),
        icon: 'folderNew',
        shortcut: '⌘O',
        onSelect: () => {
          close()
          onOpenProjectPicker()
        },
      },
      {
        id: 'cmd:toggle-sidebar',
        group: t('palette.commands'),
        title: t('shortcuts.toggle_sidebar'),
        icon: 'panelLeft',
        shortcut: '⌘B',
        onSelect: () => {
          close()
          onToggleSidebar()
        },
      },
      {
        id: 'cmd:toggle-right',
        group: t('palette.commands'),
        title: t('shortcuts.toggle_right_panel'),
        icon: 'panelRight',
        shortcut: '⌘⇧B',
        onSelect: () => {
          close()
          onToggleRightPanel()
        },
      },
      {
        id: 'cmd:focus-composer',
        group: t('palette.commands'),
        title: t('shortcuts.focus_composer'),
        icon: 'pencil',
        shortcut: '⌘L',
        onSelect: () => {
          close()
          onFocusComposer()
        },
      },
      {
        id: 'cmd:usage',
        group: t('palette.pages'),
        title: t('settings.usage'),
        icon: 'chartColumn',
        onSelect: () => {
          close()
          onOpenSettings('usage')
        },
      },
      {
        id: 'cmd:quota',
        group: t('palette.pages'),
        title: t('settings.quota'),
        icon: 'chartQuota',
        onSelect: () => {
          close()
          onOpenSettings('quota')
        },
      },
      {
        id: 'cmd:settings',
        group: t('palette.pages'),
        title: t('settings.title'),
        icon: 'settings',
        shortcut: '⌘,',
        onSelect: () => {
          close()
          onOpenSettings('general')
        },
      },
    ]

    const untitled = t('session.new_task')
    const taskEntries: PaletteEntry[] = sessions
      .filter((s) => {
        if (!q) return true
        return fuzzyScore(q, `${displayTitle(s, untitled)} ${projectNames.get(s.project_id) ?? ''}`) !== null
      })
      .slice(0, q ? 20 : 8)
      .map((s) => ({
        id: `task:${s.id}`,
        group: t('sidebar.tasks'),
        title: displayTitle(s, untitled),
        subtitle: projectNames.get(s.project_id),
        provider: s.provider,
        onSelect: () => {
          close()
          onSelectSession(s.id)
        },
      }))

    const matchedIds = new Set(taskEntries.map((e) => e.id))
    const matchEntries: PaletteEntry[] = messageMatches
      .filter((m) => !matchedIds.has(`task:${m.session_id}`))
      .map((m, idx) => {
        const s = sessions.find((item) => item.id === m.session_id)
        return {
          id: `match:${m.session_id}:${idx}`,
          group: t('palette.transcript_matches'),
          title: s ? displayTitle(s, untitled) : m.session_id,
          subtitle: m.snippet,
          icon: 'search',
          onSelect: () => {
            close()
            onSelectSession(m.session_id)
          },
        }
      })

    const filteredCommands = q
      ? commandList.filter((item) => fuzzyScore(q, item.title) !== null)
      : commandList

    return [...taskEntries, ...matchEntries, ...filteredCommands]
  }, [
    mode,
    query,
    sessions,
    projectNames,
    messageMatches,
    resumeSessions,
    resumeProvider,
    openedAtSeconds,
    t,
    onOpenChange,
    onNewTask,
    onOpenProjectPicker,
    onToggleSidebar,
    onToggleRightPanel,
    onFocusComposer,
    onOpenSettings,
    onSelectSession,
    onResumeProviderSession,
  ])

  const clampedActiveIndex = Math.min(activeIndex, Math.max(0, entries.length - 1))

  function handleKeyDown(event: KeyboardEvent<HTMLInputElement>) {
    if (event.key === 'ArrowDown' || (event.ctrlKey && event.key.toLowerCase() === 'n')) {
      event.preventDefault()
      setActiveIndex((i) => (entries.length ? (i + 1) % entries.length : 0))
    } else if (event.key === 'ArrowUp' || (event.ctrlKey && event.key.toLowerCase() === 'p')) {
      event.preventDefault()
      setActiveIndex((i) => (entries.length ? (i - 1 + entries.length) % entries.length : 0))
    } else if (event.key === 'Home') {
      event.preventDefault()
      setActiveIndex(0)
    } else if (event.key === 'End' && entries.length > 0) {
      event.preventDefault()
      setActiveIndex(entries.length - 1)
    } else if (event.key === 'Enter') {
      event.preventDefault()
      entries[clampedActiveIndex]?.onSelect()
    } else if (event.key === 'Escape' && mode === 'resume') {
      event.preventDefault()
      event.stopPropagation()
      setMode('commands')
      setQuery('')
      setActiveIndex(0)
    }
  }

  return (
    <>
      <div {...stylex.props(styles.searchWrap)}>
        <LauncherIcon name={mode === 'resume' ? 'rewind' : 'search'} size="md" />
        <input
          ref={inputRef}
          value={query}
          onChange={(e) => {
            setQuery(e.target.value)
            setActiveIndex(0)
          }}
          onKeyDown={handleKeyDown}
          placeholder={
            mode === 'resume' ? t('palette.resume_placeholder') : t('palette.placeholder')
          }
          {...stylex.props(styles.input)}
        />
      </div>

      <div {...stylex.props(styles.list)}>
        {loadingResume && mode === 'resume' ? (
          <div {...stylex.props(styles.empty)}>
            <LauncherIcon name="loaderCircle" size="md" spin />
          </div>
        ) : entries.length === 0 ? (
          <div {...stylex.props(styles.empty)}>{t('palette.no_results')}</div>
        ) : (
          entries.map((entry, idx) => {
            const showGroup = idx === 0 || entries[idx - 1].group !== entry.group
            return (
              <div key={entry.id}>
                {showGroup ? <div {...stylex.props(styles.section)}>{entry.group}</div> : null}
                <button
                  type="button"
                  onMouseEnter={() => setActiveIndex(idx)}
                  onClick={entry.onSelect}
                  {...stylex.props(styles.row, idx === clampedActiveIndex && styles.rowActive)}
                >
                  {entry.provider ? (
                    <ProviderIcon provider={entry.provider} size="sm" />
                  ) : entry.icon ? (
                    <LauncherIcon name={entry.icon} size="sm" />
                  ) : null}
                  <div {...stylex.props(styles.rowMain)}>
                    <span {...stylex.props(styles.rowTitle)}>{entry.title}</span>
                    {entry.subtitle ? (
                      <span {...stylex.props(styles.rowSub)}>{entry.subtitle}</span>
                    ) : null}
                  </div>
                  {entry.shortcut ? (
                    <span {...stylex.props(styles.shortcut)}>{entry.shortcut}</span>
                  ) : null}
                </button>
              </div>
            )
          })
        )}
      </div>
    </>
  )
}
