import { DaemonFilePicker } from './daemon-file-picker'
import * as stylex from '@stylexjs/stylex'
import type {
  DaemonSettings,
  McpTransportKind,
  Project,
  ProviderKind,
  ProviderMcpConfig,
  ProviderMcpServer,
  ProviderSkillInfo,
} from '@launcher/client'
import {
  commandsAreSessionScoped,
  providerCommand,
  supportsComputerUse,
  supportsConversationFork,
  supportsMcp,
  supportsModelDiscovery,
  supportsUsageHistory,
} from '@launcher/client/usage'
import { useQueryClient } from '@tanstack/react-query'
import { toast } from '@ui-sdk/react/toast'
import { useMemo, useRef, useState } from 'react'
import { useProviderInspect, useProviderProbe } from '@/hooks/use-daemon-data'
import {
  daemonKeys,
  deleteProviderMcp,
  deleteProviderSkill,
  readProviderMcp,
  readProviderSkill,
  refreshProviderModels,
  setProviderMcpEnabled,
  updateDaemonSettings,
  upsertProviderMcp,
  upsertProviderSkill,
} from '@/lib/daemon-api'
import { useProviderUpdate } from '@/hooks/use-provider-update'
import { daemonScopeKey } from '@/lib/connection'
import { useDaemon } from '@/lib/daemon-context'
import { useRuntime } from '@/lib/runtime-context'
import { useI18n } from '@/lib/i18n'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { LauncherIcon, ProviderIcon, providerMeta, type LauncherIconName } from './launcher-icon'
import {
  Button,
  IconButton,
  ModalDialog,
  ModalTitle,
  Segmented,
  Skeleton,
  TextArea,
  TextField,
  ToggleSwitch,
} from './primitives'
import {
  browserProviderProbeStorage,
  writeProviderProbeCache,
} from '@/lib/provider-probe-cache'
import {
  isFavoriteModel,
  toggleFavoriteModel,
  useFavoriteModels,
} from '@/lib/favorite-models'
import { QuotaSettings } from './quota-settings'
import { SingleProviderUsage } from './usage-settings'

type ProviderTab = 'general' | 'models' | 'commands' | 'skills' | 'mcp' | 'usage' | 'quota'

const PROJECT_SKILL_PROVIDERS = new Set<ProviderKind>([
  'claude',
  'codex',
  'openCode',
  'cursor',
  'fx',
  'pi',
  'ohMyPi',
  'antigravity',
])

const PROJECT_MCP_PROVIDERS = new Set<ProviderKind>([
  'claude',
  'cursor',
  'openCode',
  'pi',
  'ohMyPi',
  'amp',
  'kimi',
])

function isValidHttpUrl(value: string): boolean {
  try {
    const parsed = new URL(value)
    return (parsed.protocol === 'http:' || parsed.protocol === 'https:') && Boolean(parsed.host)
  } catch {
    return false
  }
}

/** Round-trip-safe CLI argument tokenizer matching desktop `parse_cli_args`. */
function parseCliArgs(input: string): string[] {
  const args: string[] = []
  let current = ''
  let inToken = false
  let quote: '"' | "'" | null = null
  for (let i = 0; i < input.length; i += 1) {
    const ch = input[i]!
    if (quote) {
      if (ch === '\\' && quote === '"' && i + 1 < input.length) {
        current += input[++i]!
      } else if (ch === quote) {
        quote = null
      } else {
        current += ch
      }
      inToken = true
      continue
    }
    if (ch === '"' || ch === "'") {
      quote = ch
      inToken = true
    } else if (ch === '\\' && i + 1 < input.length) {
      current += input[++i]!
      inToken = true
    } else if (/\s/.test(ch)) {
      if (inToken) {
        args.push(current)
        current = ''
        inToken = false
      }
    } else {
      current += ch
      inToken = true
    }
  }
  if (inToken) args.push(current)
  return args
}

function formatCliArgs(args: readonly string[]): string {
  return args
    .map((arg) => {
      if (arg === '') return '""'
      if (/[\s"'\\]/.test(arg)) {
        return `"${arg.replace(/\\/g, '\\\\').replace(/"/g, '\\"')}"`
      }
      return arg
    })
    .join(' ')
}

function formatKeyValueLines(pairs: ReadonlyArray<readonly [string, string]>, sep: string): string {
  return pairs.map(([k, v]) => `${k}${sep}${v}`).join('\n')
}

function parseKeyValueLines(text: string, sep: '=' | ':'): Array<[string, string]> {
  const out: Array<[string, string]> = []
  for (const raw of text.split(/\r?\n/)) {
    const line = raw.trim()
    if (!line || line.startsWith('#')) continue
    let idx = line.indexOf(sep)
    if (idx <= 0 && sep === ':') {
      idx = line.indexOf('=')
    }
    if (idx <= 0) continue
    const key = line.slice(0, idx).trim()
    const val = line.slice(idx + 1).trim()
    if (key) out.push([key, val])
  }
  return out
}

const styles = stylex.create({
  twoCardRoot: {
    flex: 1,
    minHeight: 0,
    display: 'flex',
    gap: 4,
    padding: 4,
    backgroundColor: colors.sidebar,
  },
  leftCard: {
    width: 238,
    flexShrink: 0,
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.surface,
    padding: 14,
    display: 'flex',
    flexDirection: 'column',
    gap: 14,
    overflowY: 'auto',
  },
  rightCard: {
    flex: 1,
    minWidth: 0,
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.surface,
    display: 'flex',
    flexDirection: 'column',
    overflow: 'hidden',
  },
  rightTopBar: {
    minHeight: 52,
    flexShrink: 0,
    paddingInline: 24,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 12,
  },
  rightTopTitle: {
    margin: 0,
    fontSize: fonts.headline,
    fontWeight: 600,
    color: colors.text,
  },
  providerHead: {
    display: 'flex',
    alignItems: 'center',
    gap: 10,
  },
  providerIconBox: {
    width: 34,
    height: 34,
    borderRadius: radii.md,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.raised,
    display: 'inline-flex',
    alignItems: 'center',
    justifyContent: 'center',
    flexShrink: 0,
  },
  dimmed: {
    opacity: 0.45,
  },
  enableCard: {
    borderRadius: radii.md,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.raised,
    paddingBlock: 8,
    paddingInline: 10,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 8,
    fontSize: fonts.subhead,
    color: colors.text,
  },
  navList: {
    display: 'flex',
    flexDirection: 'column',
    gap: 2,
  },
  navBtn: {
    height: 32,
    paddingInline: 10,
    borderRadius: radii.sm,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 8,
    fontSize: fonts.body,
    color: colors.textSecondary,
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.sidebarItemHover,
    },
    cursor: 'pointer',
    transitionProperty: 'background-color, color',
    transitionDuration: '120ms',
  },
  navBtnActive: {
    backgroundColor: colors.sidebarItemBg,
    color: colors.text,
    fontWeight: 500,
  },
  navLeft: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 8,
    minWidth: 0,
  },
  badge: {
    fontSize: fonts.caption,
    color: colors.textTertiary,
    backgroundColor: colors.overlay,
    borderRadius: radii.full,
    paddingInline: 6,
    paddingBlock: 1,
    fontVariantNumeric: 'tabular-nums',
  },
  scrollPane: {
    flex: 1,
    minHeight: 0,
    overflowY: 'auto',
    padding: 24,
  },
  sectionInner: {
    maxWidth: 820,
    marginInline: 'auto',
    display: 'flex',
    flexDirection: 'column',
    gap: 16,
  },
  groupCard: {
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.raised,
    overflow: 'hidden',
  },
  groupHeader: {
    paddingBlock: 10,
    paddingInline: 16,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 10,
    fontSize: fonts.subhead,
    fontWeight: 500,
    color: colors.textSecondary,
  },
  row: {
    paddingBlock: 12,
    paddingInline: 16,
    borderTopWidth: 1,
    borderTopStyle: 'solid',
    borderTopColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 14,
  },
  rowFirst: {
    borderTopWidth: 0,
  },
  rowLeft: {
    minWidth: 0,
    flex: 1,
    display: 'flex',
    flexDirection: 'column',
    gap: 3,
  },
  rowTitle: {
    fontSize: fonts.body,
    fontWeight: 500,
    color: colors.text,
    display: 'flex',
    alignItems: 'center',
    flexWrap: 'wrap',
    gap: 6,
  },
  rowSub: {
    fontSize: fonts.caption,
    color: colors.textTertiary,
    fontFamily: fonts.mono,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  rowDesc: {
    fontSize: fonts.subhead,
    color: colors.textSecondary,
  },
  pill: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 4,
    paddingInline: 7,
    paddingBlock: 2,
    borderRadius: radii.full,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.overlay,
    fontSize: fonts.caption,
    color: colors.textSecondary,
  },
  banner: {
    paddingBlock: 10,
    paddingInline: 14,
    borderRadius: radii.md,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.overlay,
    fontSize: fonts.subhead,
    color: colors.textSecondary,
  },
  warningBanner: {
    paddingBlock: 10,
    paddingInline: 14,
    borderRadius: radii.md,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: colors.overlay,
    fontSize: fonts.subhead,
    color: colors.warning,
  },
  toolbar: {
    display: 'flex',
    alignItems: 'center',
    gap: 8,
    flexWrap: 'wrap',
  },
  modalHead: {
    paddingBlock: 12,
    paddingInline: 16,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
  },
  modalBody: {
    padding: 16,
    display: 'flex',
    flexDirection: 'column',
    gap: 12,
    maxHeight: '72vh',
    overflowY: 'auto',
  },
  modalFoot: {
    paddingBlock: 10,
    paddingInline: 16,
    borderTopWidth: 1,
    borderTopStyle: 'solid',
    borderTopColor: colors.border,
    display: 'flex',
    justifyContent: 'flex-end',
    gap: 8,
  },
  fieldLabel: {
    fontSize: fonts.caption,
    fontWeight: 500,
    color: colors.textSecondary,
    marginBottom: 4,
    display: 'block',
  },
  flex1: {
    flex: 1,
    minWidth: 0,
  },
})

export function ProviderSettingsPage({
  provider,
  settings,
  projects,
  activeProjectRoot,
  onOpenFullUsage,
  onOpenFullQuota,
}: {
  provider: ProviderKind
  settings: DaemonSettings | undefined
  projects: Project[]
  activeProjectRoot: string | null
  onOpenFullUsage?: () => void
  onOpenFullQuota?: () => void
}) {
  const { t } = useI18n()
  const { client, config } = useDaemon()
  const { restartProvider, restartingProviders } = useRuntime()
  const queryClient = useQueryClient()
  const meta = providerMeta(provider)

  // Remember selected section per provider (mirrors desktop `section_by_provider`).
  const [sectionByProvider, setSectionByProvider] = useState<
    Partial<Record<ProviderKind, ProviderTab>>
  >({})

  const navItems = useMemo(() => {
    const items: Array<{ id: ProviderTab; label: string; icon: LauncherIconName; count?: number }> = [
      { id: 'general', label: t('settings.general'), icon: 'settings' },
      {
        id: 'models',
        label: provider === 'amp' ? t('provider_page.section_modes') : t('providers.models'),
        icon: 'sparkle',
      },
      { id: 'commands', label: t('providers.commands'), icon: 'slash' },
    ]
    if (supportsUsageHistory(provider)) {
      items.push({ id: 'usage', label: t('settings.usage'), icon: 'chartColumn' })
    }
    items.push({ id: 'quota', label: t('settings.quota'), icon: 'chartQuota' })
    items.push({ id: 'skills', label: t('providers.skills'), icon: 'wrench' })
    if (supportsMcp(provider)) {
      items.push({ id: 'mcp', label: 'MCP', icon: 'server' })
    }
    return items
  }, [provider, t])

  const storedTab = sectionByProvider[provider] ?? 'general'
  const tab: ProviderTab = navItems.some((item) => item.id === storedTab) ? storedTab : 'general'
  const setTab = (next: ProviderTab) =>
    setSectionByProvider((prev) => ({ ...prev, [provider]: next }))

  const [choosingBinary, setChoosingBinary] = useState(false)
  const savedBinary = settings?.provider_binary_overrides?.[provider] ?? ''
  const binaryKey = `${provider}\0${savedBinary}`
  const [binaryState, setBinaryState] = useState<{ key: string; value: string } | null>(null)
  const binaryDraft = binaryState?.key === binaryKey ? binaryState.value : savedBinary
  const setBinaryDraft = (value: string) => setBinaryState({ key: binaryKey, value })

  const [actionPending, setBusyAction] = useState(false)
  const restarting = restartingProviders.has(provider)
  const [searchFilter, setSearchFilter] = useState('')
  const [confirmDeleteSkill, setConfirmDeleteSkill] = useState<string | null>(null)
  const [confirmDeleteMcp, setConfirmDeleteMcp] = useState<string | null>(null)
  const favoriteModels = useFavoriteModels()
  const scrollPaneRef = useRef<HTMLDivElement>(null)

  // Skill editor modal state
  const [skillModal, setSkillModal] = useState<{
    open: boolean
    originalPath?: string
    scope: 'user' | 'project' | 'crossTool'
    name: string
    description: string
    body: string
    error?: string
  }>({ open: false, scope: 'user', name: '', description: '', body: '' })

  // MCP editor modal state (preserves env, headers, sse, scope, enabled)
  const [mcpModal, setMcpModal] = useState<{
    open: boolean
    originalName?: string
    name: string
    scope: 'user' | 'project'
    configPath?: string
    transport: 'stdio' | 'http' | 'sse'
    command: string
    args: string
    url: string
    envText: string
    headersText: string
    enabled: boolean
    error?: string
  }>({
    open: false,
    name: '',
    scope: 'user',
    transport: 'stdio',
    command: '',
    args: '',
    url: '',
    envText: '',
    headersText: '',
    enabled: true,
  })

  const inspectQuery = useProviderInspect(provider, activeProjectRoot)
  const probeQuery = useProviderProbe(provider)
  const snapshot = inspectQuery.data
  const probe = probeQuery.data
  const update = useProviderUpdate(provider, probe, savedBinary || null, () => void inspectQuery.refetch())
  const busyAction = actionPending || restarting || update.busy
  const installed = probe?.installed === true
  const enabled = installed && !(settings?.disabled_providers ?? []).includes(provider)
  const isDirtyBinary = binaryDraft.trim() !== savedBinary.trim()

  const filteredCommands = useMemo(() => {
    const raw = (snapshot?.commands ?? []).filter((c) => String(c.scope) !== 'skill')
    const q = searchFilter.trim().toLowerCase()
    if (!q) return raw
    return raw.filter(
      (c) =>
        c.name.toLowerCase().includes(q) ||
        (c.description ?? '').toLowerCase().includes(q),
    )
  }, [snapshot?.commands, searchFilter])

  const filteredSkills = useMemo(() => {
    const raw = snapshot?.skills ?? []
    const q = searchFilter.trim().toLowerCase()
    if (!q) return raw
    return raw.filter(
      (s) =>
        s.name.toLowerCase().includes(q) ||
        s.description.toLowerCase().includes(q) ||
        (s.path ?? '').toLowerCase().includes(q),
    )
  }, [snapshot?.skills, searchFilter])

  const filteredMcp = useMemo(() => {
    const raw = snapshot?.mcpServers ?? []
    const q = searchFilter.trim().toLowerCase()
    if (!q) return raw
    return raw.filter(
      (m) =>
        m.name.toLowerCase().includes(q) ||
        m.target.toLowerCase().includes(q) ||
        m.source.toLowerCase().includes(q),
    )
  }, [snapshot?.mcpServers, searchFilter])

  const groupedModels = useMemo(() => {
    const raw = probe?.models ?? []
    const q = searchFilter.trim().toLowerCase()
    const filtered = q
      ? raw.filter(
          (m) =>
            m.name.toLowerCase().includes(q) ||
            m.id.toLowerCase().includes(q) ||
            (m.sub_provider ?? '').toLowerCase().includes(q),
        )
      : raw
    const groups = new Map<string, typeof filtered>()
    for (const model of filtered) {
      const key = model.sub_provider?.trim() || ''
      const arr = groups.get(key)
      if (arr) arr.push(model)
      else groups.set(key, [model])
    }
    return [...groups.entries()]
  }, [probe?.models, searchFilter])

  async function saveSettingsPatch(next: DaemonSettings) {
    if (!client || !config || !settings) return
    const key = daemonKeys.settings(config.address)
    try {
      const saved = await updateDaemonSettings(client, settings, next)
      queryClient.setQueryData(key, saved)
    } catch (error) {
      void queryClient.invalidateQueries({ queryKey: key })
      throw error
    }
  }

  async function toggleEnabled(nextEnabled: boolean) {
    if (!settings || !installed) return
    const current = settings.disabled_providers ?? []
    const disabled_providers = nextEnabled
      ? current.filter((p) => p !== provider)
      : Array.from(new Set([...current, provider]))
    try {
      await saveSettingsPatch({ ...settings, disabled_providers })
      if (!nextEnabled && config) {
        queryClient.removeQueries({
          queryKey: daemonKeys.planUsage(config.address, provider),
        })
      }
    } catch (cause) {
      toast.error(cause instanceof Error ? cause.message : String(cause))
    }
  }

  async function saveBinaryOverride(nextValue?: string) {
    if (!settings || !config) return
    const trimmed = (nextValue ?? binaryDraft).trim()
    const overrides = { ...settings.provider_binary_overrides }
    if (trimmed) overrides[provider] = trimmed
    else delete overrides[provider]
    setBusyAction(true)
    try {
      await saveSettingsPatch({ ...settings, provider_binary_overrides: overrides })
      setBinaryDraft(trimmed)
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: daemonKeys.providers(config.address) }),
        queryClient.invalidateQueries({ queryKey: daemonKeys.composerSources(config.address) }),
      ])
      toast.success(t('actions.saved'))
    } catch (cause) {
      toast.error(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setBusyAction(false)
    }
  }

  async function handleRedetect() {
    if (!config) return
    setBusyAction(true)
    try {
      await queryClient.invalidateQueries({ queryKey: daemonKeys.providers(daemonScopeKey(config)) })
      await Promise.all([probeQuery.refetch(), inspectQuery.refetch()])
    } finally {
      setBusyAction(false)
    }
  }

  async function handleRefreshModels() {
    if (!client || !config) return
    setBusyAction(true)
    try {
      const override = settings?.provider_binary_overrides?.[provider] ?? null
      const fresh = await refreshProviderModels(client, provider, override)
      const scopeKey = daemonScopeKey(config)
      queryClient.setQueryData(daemonKeys.provider(scopeKey, provider, override), fresh)
      writeProviderProbeCache(
        browserProviderProbeStorage(),
        scopeKey,
        provider,
        override,
        fresh,
      )
      toast.success(t('providers.models_refreshed'))
    } catch (cause) {
      toast.error(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setBusyAction(false)
    }
  }

  function toggleFavorite(modelId: string) {
    toggleFavoriteModel(provider, modelId)
  }

  async function openSkillEditor(skill?: ProviderSkillInfo) {
    if (!skill) {
      setSkillModal({
        open: true,
        scope: provider === 'deepSeek' ? 'crossTool' : 'user',
        name: '',
        description: '',
        body: '',
      })
      return
    }
    if (!client || !skill.path || !skill.editable) return
    try {
      const doc = await readProviderSkill(client, provider, skill.path, activeProjectRoot)
      const normalizedScope =
        doc.scope === 'project' || doc.scope === 'crossTool' ? doc.scope : 'user'
      setSkillModal({
        open: true,
        originalPath: doc.path,
        scope: normalizedScope,
        name: doc.name,
        description: doc.description,
        body: doc.body,
      })
    } catch (cause) {
      toast.error(cause instanceof Error ? cause.message : String(cause))
    }
  }

  async function saveSkill() {
    if (!client || !skillModal.name.trim()) return
    setBusyAction(true)
    try {
      await upsertProviderSkill(client, {
        provider,
        projectRoot: activeProjectRoot,
        scope: skillModal.scope,
        originalPath: skillModal.originalPath,
        name: skillModal.name.trim(),
        description: skillModal.description.trim(),
        body: skillModal.body,
      })
      setSkillModal((s) => ({ ...s, open: false, error: undefined }))
      await inspectQuery.refetch()
      toast.success(t('actions.saved'))
    } catch (cause) {
      const msg = cause instanceof Error ? cause.message : String(cause)
      setSkillModal((s) => ({ ...s, error: msg }))
      toast.error(msg)
    } finally {
      setBusyAction(false)
    }
  }

  async function removeSkill(skill: ProviderSkillInfo) {
    if (!client || !skill.path || !skill.editable) return
    try {
      await deleteProviderSkill(client, provider, skill.path, activeProjectRoot)
      setConfirmDeleteSkill(null)
      await inspectQuery.refetch()
      toast.success(t('actions.removed'))
    } catch (cause) {
      toast.error(cause instanceof Error ? cause.message : String(cause))
    }
  }

  async function openMcpEditor(server?: ProviderMcpServer) {
    if (!server) {
      setMcpModal({
        open: true,
        name: '',
        scope: 'user',
        transport: 'stdio',
        command: '',
        args: '',
        url: '',
        envText: '',
        headersText: '',
        enabled: true,
      })
      return
    }
    if (!client || !server.editable) return
    try {
      const cfg = await readProviderMcp(client, {
        provider,
        projectRoot: activeProjectRoot,
        name: server.name,
        scope: server.scope ?? 'user',
        configPath: server.configPath,
      })
      const transport: 'stdio' | 'http' | 'sse' =
        cfg.transport === 'http' || cfg.transport === 'sse' ? cfg.transport : 'stdio'
      setMcpModal({
        open: true,
        originalName: cfg.name,
        name: cfg.name,
        scope: cfg.scope === 'project' ? 'project' : 'user',
        configPath: cfg.configPath,
        transport,
        command: cfg.command ?? '',
        args: formatCliArgs(cfg.args ?? []),
        url: cfg.url ?? '',
        envText: formatKeyValueLines(cfg.env ?? [], '='),
        headersText: formatKeyValueLines(cfg.headers ?? [], ': '),
        enabled: cfg.enabled,
      })
    } catch (cause) {
      toast.error(cause instanceof Error ? cause.message : String(cause))
    }
  }

  async function saveMcp() {
    if (!client || !mcpModal.name.trim()) return
    const isStdio = mcpModal.transport === 'stdio'
    if (isStdio && !mcpModal.command.trim()) {
      setMcpModal((m) => ({ ...m, error: t('provider_page.validation_mcp_command_required') }))
      return
    }
    if (!isStdio && !isValidHttpUrl(mcpModal.url.trim())) {
      setMcpModal((m) => ({ ...m, error: t('provider_page.validation_mcp_url_required') }))
      return
    }
    setBusyAction(true)
    try {
      const cfg: ProviderMcpConfig = {
        name: mcpModal.name.trim(),
        scope: mcpModal.scope,
        configPath: mcpModal.configPath,
        enabled: mcpModal.enabled,
        transport: mcpModal.transport as McpTransportKind,
        command: isStdio ? mcpModal.command.trim() : undefined,
        args: isStdio ? parseCliArgs(mcpModal.args) : [],
        url: !isStdio ? mcpModal.url.trim() : undefined,
        env: isStdio ? parseKeyValueLines(mcpModal.envText, '=') : [],
        headers: !isStdio ? parseKeyValueLines(mcpModal.headersText, ':') : [],
      }
      await upsertProviderMcp(client, {
        provider,
        projectRoot: activeProjectRoot,
        originalName: mcpModal.originalName,
        config: cfg,
      })
      setMcpModal((m) => ({ ...m, open: false, error: undefined }))
      await inspectQuery.refetch()
      toast.success(t('actions.saved'))
    } catch (cause) {
      const msg = cause instanceof Error ? cause.message : String(cause)
      setMcpModal((m) => ({ ...m, error: msg }))
      toast.error(msg)
    } finally {
      setBusyAction(false)
    }
  }

  async function toggleMcp(server: ProviderMcpServer, nextEnabled: boolean) {
    if (!client || !server.editable) return
    try {
      await setProviderMcpEnabled(client, {
        provider,
        projectRoot: activeProjectRoot,
        name: server.name,
        scope: server.scope ?? 'user',
        configPath: server.configPath,
        enabled: nextEnabled,
      })
      await inspectQuery.refetch()
    } catch (cause) {
      toast.error(cause instanceof Error ? cause.message : String(cause))
    }
  }

  async function removeMcp(server: ProviderMcpServer) {
    if (!client || !server.editable) return
    try {
      await deleteProviderMcp(client, {
        provider,
        projectRoot: activeProjectRoot,
        name: server.name,
        scope: server.scope ?? 'user',
        configPath: server.configPath,
      })
      setConfirmDeleteMcp(null)
      await inspectQuery.refetch()
      toast.success(t('actions.removed'))
    } catch (cause) {
      toast.error(cause instanceof Error ? cause.message : String(cause))
    }
  }

  const counts: Partial<Record<ProviderTab, number>> = {
    models: probe?.models.length,
    commands: (snapshot?.commands ?? []).filter((c) => String(c.scope) !== 'skill').length,
    skills: snapshot?.skills.length,
    mcp: snapshot?.mcpServers.length,
  }

  const statusText = probeQuery.isPending
    ? t('common.checking')
    : !installed
      ? t('providers.not_installed')
      : !enabled
        ? t('providers.disabled')
        : probe?.version
          ? `v${probe.version}`
          : t('provider_page.status_installed')

  const activeNav = navItems.find((item) => item.id === tab)

  return (
    <div {...stylex.props(styles.twoCardRoot)}>
      <DaemonFilePicker key={provider} open={choosingBinary} onOpenChange={setChoosingBinary}
        mode="file" onSelect={setBinaryDraft} />
      <div {...stylex.props(styles.leftCard)}>
        <div {...stylex.props(styles.providerHead)}>
          <span {...stylex.props(styles.providerIconBox, (!installed || !enabled) && styles.dimmed)}>
            <ProviderIcon provider={provider} size="lg" />
          </span>
          <div style={{ minWidth: 0 }}>
            <div style={{ fontSize: 14, fontWeight: 600 }}>{meta.name}</div>
            <div style={{ fontSize: 11, color: 'var(--launcher-text-tertiary)' }}>{statusText}</div>
            {probe?.instance_id ? (
              <div style={{ fontSize: 12, color: 'var(--launcher-text-secondary)' }}>
                {t('provider_page.instance', { id: probe.instance_id.slice(0, 8) })}
                {' · '}
                {t(probe.catalog_source === 'live' ? 'provider_page.catalog_live'
                  : probe.catalog_source === 'cached' ? 'provider_page.catalog_cached'
                    : 'provider_page.catalog_builtin')}
              </div>
            ) : null}
          </div>
        </div>

        <div {...stylex.props(styles.enableCard)}>
          <div style={{ display: 'flex', flexDirection: 'column', gap: 1, minWidth: 0 }}>
            <span>
              {!installed
                ? t('providers.not_installed')
                : enabled
                  ? t('providers.enabled')
                  : t('providers.disabled')}
            </span>
            <span style={{ fontSize: 11, fontFamily: 'var(--launcher-mono)', color: 'var(--launcher-text-tertiary)' }}>
              {providerCommand(provider)}
            </span>
          </div>
          <ToggleSwitch
            checked={enabled}
            disabled={!installed}
            onCheckedChange={(next) => void toggleEnabled(next)}
            aria-label={meta.name}
          />
        </div>

        <nav {...stylex.props(styles.navList)}>
          {navItems.map((item) => {
            const count = counts[item.id]
            return (
              <button
                key={item.id}
                type="button"
                onClick={() => {
                  setTab(item.id)
                  setSearchFilter('')
                  scrollPaneRef.current?.scrollTo({ top: 0 })
                }}
                {...stylex.props(styles.navBtn, tab === item.id && styles.navBtnActive)}
              >
                <span {...stylex.props(styles.navLeft)}>
                  <LauncherIcon name={item.icon} size="sm" />
                  <span>{item.label}</span>
                </span>
                {count !== undefined && count > 0 ? (
                  <span {...stylex.props(styles.badge)}>{count}</span>
                ) : null}
              </button>
            )
          })}
        </nav>
      </div>

      <div {...stylex.props(styles.rightCard)}>
        <div {...stylex.props(styles.rightTopBar)}>
          <h2 {...stylex.props(styles.rightTopTitle)}>{activeNav?.label ?? meta.name}</h2>
          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
            {tab === 'models' && supportsModelDiscovery(provider) ? (
              <Button
                variant="secondary"
                size="sm"
                disabled={busyAction}
                onClick={() => void handleRefreshModels()}
              >
                <LauncherIcon name="rotateCw" size="xs" spin={busyAction} />
                <span>{t('actions.refresh')}</span>
              </Button>
            ) : null}
            {tab === 'skills' ? (
              <Button variant="primary" size="sm" onClick={() => void openSkillEditor()}>
                <LauncherIcon name="plus" size="xs" />
                <span>{t('provider_page.new_skill')}</span>
              </Button>
            ) : null}
            {tab === 'mcp' ? (
              <Button variant="primary" size="sm" onClick={() => void openMcpEditor()}>
                <LauncherIcon name="plus" size="xs" />
                <span>{t('provider_page.add_mcp')}</span>
              </Button>
            ) : null}
          </div>
        </div>

        <div ref={scrollPaneRef} {...stylex.props(styles.scrollPane)}>
          <div {...stylex.props(styles.sectionInner)}>
            {tab === 'usage' ? (
              <SingleProviderUsage
                provider={provider}
                projects={projects}
                onOpenFullUsage={onOpenFullUsage}
              />
            ) : tab === 'quota' ? (
              <QuotaSettings
                key={provider}
                settings={settings}
                initialProvider={provider}
                onOpenFullQuota={onOpenFullQuota}
              />
            ) : tab === 'general' ? (
              <>
                <div {...stylex.props(styles.groupCard)}>
                  <div {...stylex.props(styles.row, styles.rowFirst)}>
                    <div {...stylex.props(styles.rowLeft)}>
                      <span {...stylex.props(styles.rowTitle)}>
                        <span>{meta.name}</span>
                        <span {...stylex.props(styles.pill)}>{statusText}</span>
                      </span>
                      <span {...stylex.props(styles.rowSub)}>
                        {probe?.path ?? providerCommand(provider)}
                      </span>
                    </div>
                    <div style={{ display: 'inline-flex', gap: 6, flexWrap: 'wrap' }}>
                      <Button
                        variant="secondary"
                        size="sm"
                        disabled={busyAction}
                        onClick={() => void handleRedetect()}
                      >
                        <LauncherIcon name="rotateCw" size="xs" spin={probeQuery.isFetching} />
                        <span>{t('actions.refresh')}</span>
                      </Button>
                      {probe?.path ? (
                        <Button
                          variant="secondary"
                          size="sm"
                          disabled={busyAction}
                          onClick={() => void restartProvider(provider)}
                        >
                          {t(restarting ? 'models.restarting' : 'models.restart')}
                        </Button>
                      ) : null}
                      {probe?.path || update.busy ? (
                        <Button
                          variant="secondary"
                          size="sm"
                          disabled={busyAction && !update.canCancel}
                          onClick={() => void update.activate()}
                        >
                          {update.label}
                        </Button>
                      ) : null}
                    </div>
                  </div>
                  {probe?.version ? (
                    <div {...stylex.props(styles.row)}>
                      <div {...stylex.props(styles.rowLeft)}>
                        <span {...stylex.props(styles.rowTitle)}>
                          {t('provider_page.version_label')}
                        </span>
                        <span {...stylex.props(styles.rowSub)}>v{probe.version}</span>
                      </div>
                    </div>
                  ) : null}
                </div>

                <div {...stylex.props(styles.groupCard)}>
                  <div {...stylex.props(styles.row, styles.rowFirst)}>
                    <div {...stylex.props(styles.rowLeft)}>
                      <span {...stylex.props(styles.rowTitle)}>{t('providers.binary_path')}</span>
                      <span {...stylex.props(styles.rowSub)}>
                        {savedBinary ? savedBinary : providerCommand(provider)}
                      </span>
                    </div>
                    <div style={{ display: 'inline-flex', gap: 6, width: 320, flexShrink: 0 }}>
                      <TextField
                        size="compact"
                        mono
                        value={binaryDraft}
                        onChange={(e) => setBinaryDraft(e.target.value)}
                        placeholder={`/usr/local/bin/${providerCommand(provider)}`}
                        xstyle={styles.flex1}
                      />
                      <Button variant="ghost" size="sm" disabled={busyAction}
                        onClick={() => setChoosingBinary(true)}>
                        {t('file_picker.show_files')}
                      </Button>
                      <Button
                        variant="secondary"
                        size="sm"
                        disabled={busyAction || !isDirtyBinary}
                        onClick={() => void saveBinaryOverride()}
                      >
                        {t('actions.save')}
                      </Button>
                      {savedBinary ? (
                        <Button
                          variant="ghost"
                          size="sm"
                          disabled={busyAction}
                          onClick={() => void saveBinaryOverride('')}
                        >
                          {t('common.reset')}
                        </Button>
                      ) : null}
                    </div>
                  </div>
                </div>

                <div {...stylex.props(styles.groupCard)}>
                  <div {...stylex.props(styles.row, styles.rowFirst)}>
                    <div {...stylex.props(styles.rowLeft)}>
                      <span {...stylex.props(styles.rowTitle)}>
                        {t('provider_page.capabilities_title')}
                      </span>
                      <div style={{ display: 'flex', flexWrap: 'wrap', gap: 6, marginTop: 4 }}>
                        <span {...stylex.props(styles.pill)}>
                          <LauncherIcon
                            name={supportsModelDiscovery(provider) ? 'check' : 'x'}
                            size="xs"
                          />
                          <span>{t('providers.models')}</span>
                        </span>
                        <span {...stylex.props(styles.pill)}>
                          <LauncherIcon name={supportsMcp(provider) ? 'check' : 'x'} size="xs" />
                          <span>MCP</span>
                        </span>
                        <span {...stylex.props(styles.pill)}>
                          <LauncherIcon
                            name={supportsUsageHistory(provider) ? 'check' : 'x'}
                            size="xs"
                          />
                          <span>{t('settings.usage')}</span>
                        </span>
                        <span {...stylex.props(styles.pill)}>
                          <LauncherIcon
                            name={supportsConversationFork(provider) ? 'check' : 'x'}
                            size="xs"
                          />
                          <span>{t('session.fork_task')}</span>
                        </span>
                        <span {...stylex.props(styles.pill)}>
                          <LauncherIcon
                            name={supportsComputerUse(provider) ? 'check' : 'x'}
                            size="xs"
                          />
                          <span>Computer Use</span>
                        </span>
                      </div>
                    </div>
                  </div>
                  {snapshot?.configDir ? (
                    <div {...stylex.props(styles.row)}>
                      <div {...stylex.props(styles.rowLeft)}>
                        <span {...stylex.props(styles.rowTitle)}>
                          {t('provider_page.config_dir_label')}
                        </span>
                        <span {...stylex.props(styles.rowSub)}>{snapshot.configDir}</span>
                      </div>
                    </div>
                  ) : null}
                </div>
              </>
            ) : tab === 'models' ? (
              <>
                <div {...stylex.props(styles.toolbar)}>
                  <TextField
                    leadingIcon="search"
                    value={searchFilter}
                    onChange={(e) => setSearchFilter(e.target.value)}
                    placeholder={t('models.search_placeholder')}
                    xstyle={styles.flex1}
                  />
                </div>
                {probeQuery.isPending ? (
                  <Skeleton height={160} />
                ) : groupedModels.length === 0 ? (
                  <div {...stylex.props(styles.groupCard)}>
                    <div {...stylex.props(styles.row, styles.rowFirst)}>
                      <span {...stylex.props(styles.rowDesc)}>
                        {searchFilter.trim()
                          ? t('provider_page.no_filter_matches')
                          : t('provider_page.no_models')}
                      </span>
                    </div>
                  </div>
                ) : (
                  groupedModels.map(([group, models]) => (
                    <div key={group || 'default'} {...stylex.props(styles.groupCard)}>
                      {group ? (
                        <div {...stylex.props(styles.groupHeader)}>
                          <span>{group}</span>
                          <span {...stylex.props(styles.badge)}>{models.length}</span>
                        </div>
                      ) : null}
                      {models.map((model, idx) => {
                        const isFav = isFavoriteModel(favoriteModels, provider, model.id)
                        return (
                          <div
                            key={model.id}
                            {...stylex.props(styles.row, idx === 0 && !group && styles.rowFirst)}
                          >
                            <div {...stylex.props(styles.rowLeft)}>
                              <span {...stylex.props(styles.rowTitle)}>
                                <span>{model.name}</span>
                                {model.is_default ? (
                                  <span {...stylex.props(styles.badge)}>
                                    {t('provider_page.default_badge')}
                                  </span>
                                ) : null}
                              </span>
                              <span {...stylex.props(styles.rowSub)}>{model.id}</span>
                              {model.reasoning_efforts.length > 0 ||
                              model.service_tiers.length > 0 ||
                              model.context_windows.length > 0 ? (
                                <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4, marginTop: 2 }}>
                                  {model.reasoning_efforts.map((eff) => (
                                    <span key={eff.id} {...stylex.props(styles.pill)}>
                                      {eff.label}
                                    </span>
                                  ))}
                                  {model.service_tiers.map((tier) => (
                                    <span key={tier.id} {...stylex.props(styles.pill)}>
                                      {tier.label}
                                    </span>
                                  ))}
                                  {model.context_windows.map((cw) => (
                                    <span key={cw.id} {...stylex.props(styles.pill)}>
                                      {cw.label}
                                    </span>
                                  ))}
                                </div>
                              ) : null}
                            </div>
                            <IconButton
                              icon={isFav ? 'starFilled' : 'star'}
                              size="sm"
                              active={isFav}
                              aria-label={
                                isFav
                                  ? t('provider_page.unfavorite_model')
                                  : t('provider_page.favorite_model')
                              }
                              onClick={() => toggleFavorite(model.id)}
                            />
                          </div>
                        )
                      })}
                    </div>
                  ))
                )}
              </>
            ) : inspectQuery.isPending ? (
              <Skeleton height={160} />
            ) : inspectQuery.isError ? (
              <div {...stylex.props(styles.groupCard)}>
                <div {...stylex.props(styles.row, styles.rowFirst)}>
                  <span {...stylex.props(styles.rowDesc)}>
                    {inspectQuery.error instanceof Error
                      ? inspectQuery.error.message
                      : String(inspectQuery.error)}
                  </span>
                  <Button variant="secondary" size="sm" onClick={() => void inspectQuery.refetch()}>
                    {t('provider_page.retry')}
                  </Button>
                </div>
              </div>
            ) : tab === 'commands' ? (
              <>
                <div {...stylex.props(styles.toolbar)}>
                  <TextField
                    leadingIcon="search"
                    value={searchFilter}
                    onChange={(e) => setSearchFilter(e.target.value)}
                    placeholder={t('provider_page.filter_placeholder')}
                    xstyle={styles.flex1}
                  />
                  <Button
                    variant="secondary"
                    size="sm"
                    onClick={() => void inspectQuery.refetch()}
                  >
                    <LauncherIcon name="rotateCw" size="xs" spin={inspectQuery.isFetching} />
                    <span>{t('actions.refresh')}</span>
                  </Button>
                </div>
                {commandsAreSessionScoped(provider) || snapshot?.commandsSessionScoped ? (
                  <div {...stylex.props(styles.banner)}>
                    {t('provider_page.commands_session_scoped_note', { provider: meta.name })}
                  </div>
                ) : null}
                <div {...stylex.props(styles.groupCard)}>
                  {filteredCommands.length === 0 ? (
                    <div {...stylex.props(styles.row, styles.rowFirst)}>
                      <span {...stylex.props(styles.rowDesc)}>
                        {t('provider_page.no_commands')}
                      </span>
                    </div>
                  ) : (
                    filteredCommands.map((cmd, idx) => (
                      <div
                        key={`${cmd.name}-${idx}`}
                        {...stylex.props(styles.row, idx === 0 && styles.rowFirst)}
                      >
                        <div {...stylex.props(styles.rowLeft)}>
                          <span {...stylex.props(styles.rowTitle)}>
                            <span style={{ fontFamily: 'var(--launcher-mono)' }}>/{cmd.name}</span>
                            {cmd.argument_hint ? (
                              <span {...stylex.props(styles.rowSub)}>{cmd.argument_hint}</span>
                            ) : null}
                            <span {...stylex.props(styles.pill)}>{cmd.scope}</span>
                          </span>
                          {cmd.description ? (
                            <span {...stylex.props(styles.rowDesc)}>{cmd.description}</span>
                          ) : null}
                        </div>
                        <IconButton
                          icon="copy"
                          size="sm"
                          aria-label={t('actions.copy')}
                          onClick={() => {
                            void navigator.clipboard.writeText(`/${cmd.name}`)
                            toast.success(t('actions.copy'))
                          }}
                        />
                      </div>
                    ))
                  )}
                </div>
              </>
            ) : tab === 'skills' ? (
              <>
                <div {...stylex.props(styles.toolbar)}>
                  <TextField
                    leadingIcon="search"
                    value={searchFilter}
                    onChange={(e) => setSearchFilter(e.target.value)}
                    placeholder={t('provider_page.filter_placeholder')}
                    xstyle={styles.flex1}
                  />
                  <Button
                    variant="secondary"
                    size="sm"
                    onClick={() => void inspectQuery.refetch()}
                  >
                    <LauncherIcon name="rotateCw" size="xs" spin={inspectQuery.isFetching} />
                    <span>{t('actions.refresh')}</span>
                  </Button>
                </div>
                <div {...stylex.props(styles.groupCard)}>
                  {filteredSkills.length === 0 ? (
                    <div {...stylex.props(styles.row, styles.rowFirst)}>
                      <span {...stylex.props(styles.rowDesc)}>
                        {t('provider_page.no_skills')}
                      </span>
                    </div>
                  ) : (
                    filteredSkills.map((skill, idx) => {
                      const key = skill.path ?? `${skill.source}:${skill.name}`
                      const confirming = confirmDeleteSkill === key
                      return (
                        <div key={key} {...stylex.props(styles.row, idx === 0 && styles.rowFirst)}>
                          <div {...stylex.props(styles.rowLeft)}>
                            <span {...stylex.props(styles.rowTitle)}>
                              <span>{skill.name}</span>
                              <span {...stylex.props(styles.pill)}>{skill.slashInvocation}</span>
                              {skill.nativeInvocation &&
                              skill.nativeInvocation !== skill.slashInvocation ? (
                                <span {...stylex.props(styles.pill)}>
                                  → {skill.nativeInvocation}
                                </span>
                              ) : null}
                              <span {...stylex.props(styles.pill)}>{skill.source}</span>
                            </span>
                            {skill.description ? (
                              <span {...stylex.props(styles.rowDesc)}>{skill.description}</span>
                            ) : null}
                            {skill.path ? (
                              <span {...stylex.props(styles.rowSub)}>{skill.path}</span>
                            ) : null}
                          </div>
                          {skill.editable ? (
                            <div style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                              {confirming ? (
                                <>
                                  <Button
                                    variant="destructive"
                                    size="sm"
                                    onClick={() => void removeSkill(skill)}
                                  >
                                    {t('provider_page.confirm_delete')}
                                  </Button>
                                  <Button
                                    variant="ghost"
                                    size="sm"
                                    onClick={() => setConfirmDeleteSkill(null)}
                                  >
                                    {t('actions.cancel')}
                                  </Button>
                                </>
                              ) : (
                                <>
                                  <IconButton
                                    icon="pencil"
                                    size="sm"
                                    aria-label={t('common.edit')}
                                    onClick={() => void openSkillEditor(skill)}
                                  />
                                  <IconButton
                                    icon="trash"
                                    size="sm"
                                    aria-label={t('common.delete')}
                                    onClick={() => setConfirmDeleteSkill(key)}
                                  />
                                </>
                              )}
                            </div>
                          ) : (
                            <span {...stylex.props(styles.pill)}>
                              {t('provider_page.read_only')}
                            </span>
                          )}
                        </div>
                      )
                    })
                  )}
                </div>
              </>
            ) : (
              <>
                <div {...stylex.props(styles.toolbar)}>
                  <TextField
                    leadingIcon="search"
                    value={searchFilter}
                    onChange={(e) => setSearchFilter(e.target.value)}
                    placeholder={t('provider_page.filter_placeholder')}
                    xstyle={styles.flex1}
                  />
                  <Button
                    variant="secondary"
                    size="sm"
                    onClick={() => void inspectQuery.refetch()}
                  >
                    <LauncherIcon name="rotateCw" size="xs" spin={inspectQuery.isFetching} />
                    <span>{t('actions.refresh')}</span>
                  </Button>
                </div>
                {snapshot?.mcpError ? (
                  <div {...stylex.props(styles.warningBanner)}>{snapshot.mcpError}</div>
                ) : null}
                <div {...stylex.props(styles.groupCard)}>
                  {filteredMcp.length === 0 ? (
                    <div {...stylex.props(styles.row, styles.rowFirst)}>
                      <span {...stylex.props(styles.rowDesc)}>{t('provider_page.no_mcp_servers')}</span>
                    </div>
                  ) : (
                    filteredMcp.map((server, idx) => {
                      const key = `${server.scope ?? 'user'}:${server.name}:${server.configPath ?? ''}`
                      const confirming = confirmDeleteMcp === key
                      return (
                        <div key={key} {...stylex.props(styles.row, idx === 0 && styles.rowFirst)}>
                          <div {...stylex.props(styles.rowLeft)}>
                            <span {...stylex.props(styles.rowTitle)}>
                              <span>{server.name}</span>
                              <span {...stylex.props(styles.pill)}>
                                {server.transport.toUpperCase()}
                              </span>
                              {server.scope ? (
                                <span {...stylex.props(styles.pill)}>{server.scope}</span>
                              ) : null}
                              {server.status ? (
                                <span {...stylex.props(styles.pill)}>{server.status}</span>
                              ) : null}
                            </span>
                            <span {...stylex.props(styles.rowSub)}>
                              {server.target || server.source}
                            </span>
                          </div>
                          {server.editable ? (
                            <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                              <ToggleSwitch
                                checked={server.enabled}
                                onCheckedChange={(next) => void toggleMcp(server, next)}
                                aria-label={server.name}
                              />
                              {confirming ? (
                                <>
                                  <Button
                                    variant="destructive"
                                    size="sm"
                                    onClick={() => void removeMcp(server)}
                                  >
                                    {t('provider_page.confirm_delete')}
                                  </Button>
                                  <Button
                                    variant="ghost"
                                    size="sm"
                                    onClick={() => setConfirmDeleteMcp(null)}
                                  >
                                    {t('actions.cancel')}
                                  </Button>
                                </>
                              ) : (
                                <>
                                  <IconButton
                                    icon="pencil"
                                    size="sm"
                                    aria-label={t('common.edit')}
                                    onClick={() => void openMcpEditor(server)}
                                  />
                                  <IconButton
                                    icon="trash"
                                    size="sm"
                                    aria-label={t('common.delete')}
                                    onClick={() => setConfirmDeleteMcp(key)}
                                  />
                                </>
                              )}
                            </div>
                          ) : (
                            <span {...stylex.props(styles.pill)}>
                              {t('provider_page.read_only')}
                            </span>
                          )}
                        </div>
                      )
                    })
                  )}
                </div>
              </>
            )}
          </div>
        </div>
      </div>

      {/* Skill CRUD Modal */}
      <ModalDialog
        open={skillModal.open}
        onOpenChange={(open) => setSkillModal((s) => ({ ...s, open }))}
        size="wide"
      >
        <div {...stylex.props(styles.modalHead)}>
          <ModalTitle>
            {skillModal.originalPath
              ? t('provider_page.edit_skill')
              : t('provider_page.new_skill')}
          </ModalTitle>
          <IconButton
            icon="x"
            size="sm"
            aria-label={t('actions.close')}
            onClick={() => setSkillModal((s) => ({ ...s, open: false }))}
          />
        </div>
        <div
          {...stylex.props(styles.modalBody)}
          onKeyDown={(e) => {
            if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && skillModal.name.trim()) {
              e.preventDefault()
              void saveSkill()
            }
          }}
        >
          {skillModal.error ? (
            <div {...stylex.props(styles.warningBanner)}>{skillModal.error}</div>
          ) : null}
          {!skillModal.originalPath ? (
            <div>
              <span {...stylex.props(styles.fieldLabel)}>{t('provider_page.field_scope')}</span>
              <Segmented<'user' | 'project' | 'crossTool'>
                aria-label={t('provider_page.field_scope')}
                value={skillModal.scope}
                onValueChange={(next) => setSkillModal((s) => ({ ...s, scope: next }))}
                options={[
                  ...(provider === 'deepSeek'
                    ? []
                    : [{ value: 'user' as const, label: t('provider_page.scope_user') }]),
                  ...(activeProjectRoot && PROJECT_SKILL_PROVIDERS.has(provider)
                    ? [{ value: 'project' as const, label: t('provider_page.scope_project') }]
                    : []),
                  { value: 'crossTool' as const, label: t('provider_page.source_cross_tool') },
                ]}
              />
            </div>
          ) : null}
          <div>
            <span {...stylex.props(styles.fieldLabel)}>{t('provider_page.field_skill_name')}</span>
            <TextField
              value={skillModal.name}
              onChange={(e) => setSkillModal((s) => ({ ...s, name: e.target.value }))}
              placeholder={t('provider_page.skill_name_placeholder')}
            />
          </div>
          <div>
            <span {...stylex.props(styles.fieldLabel)}>
              {t('provider_page.field_skill_description')}
            </span>
            <TextField
              value={skillModal.description}
              onChange={(e) => setSkillModal((s) => ({ ...s, description: e.target.value }))}
              placeholder={t('provider_page.skill_description_placeholder')}
            />
          </div>
          <div>
            <span {...stylex.props(styles.fieldLabel)}>{t('provider_page.field_skill_body')}</span>
            <TextArea
              rows={10}
              mono
              value={skillModal.body}
              onChange={(e) => setSkillModal((s) => ({ ...s, body: e.target.value }))}
              placeholder={t('provider_page.skill_body_placeholder')}
            />
          </div>
        </div>
        <div {...stylex.props(styles.modalFoot)}>
          <Button
            variant="ghost"
            size="sm"
            onClick={() => setSkillModal((s) => ({ ...s, open: false }))}
          >
            {t('actions.cancel')}
          </Button>
          <Button
            variant="primary"
            size="sm"
            disabled={busyAction || !skillModal.name.trim()}
            onClick={() => void saveSkill()}
          >
            {t('actions.save')}
          </Button>
        </div>
      </ModalDialog>

      {/* MCP CRUD Modal */}
      <ModalDialog
        open={mcpModal.open}
        onOpenChange={(open) => setMcpModal((m) => ({ ...m, open }))}
        size="wide"
      >
        <div {...stylex.props(styles.modalHead)}>
          <ModalTitle>
            {mcpModal.originalName ? t('provider_page.edit_mcp') : t('provider_page.add_mcp')}
          </ModalTitle>
          <IconButton
            icon="x"
            size="sm"
            aria-label={t('actions.close')}
            onClick={() => setMcpModal((m) => ({ ...m, open: false }))}
          />
        </div>
        <div
          {...stylex.props(styles.modalBody)}
          onKeyDown={(e) => {
            if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && mcpModal.name.trim()) {
              e.preventDefault()
              void saveMcp()
            }
          }}
        >
          {mcpModal.error ? (
            <div {...stylex.props(styles.warningBanner)}>{mcpModal.error}</div>
          ) : null}
          <div>
            <span {...stylex.props(styles.fieldLabel)}>{t('provider_page.field_mcp_name')}</span>
            <TextField
              value={mcpModal.name}
              onChange={(e) => setMcpModal((m) => ({ ...m, name: e.target.value }))}
              placeholder={t('provider_page.mcp_name_placeholder')}
            />
          </div>
          {!mcpModal.originalName && activeProjectRoot && PROJECT_MCP_PROVIDERS.has(provider) ? (
            <div>
              <span {...stylex.props(styles.fieldLabel)}>{t('provider_page.field_scope')}</span>
              <Segmented<'user' | 'project'>
                aria-label={t('provider_page.field_scope')}
                value={mcpModal.scope}
                onValueChange={(next) => setMcpModal((m) => ({ ...m, scope: next }))}
                options={[
                  { value: 'user', label: t('provider_page.scope_user') },
                  { value: 'project', label: t('provider_page.scope_project') },
                ]}
              />
            </div>
          ) : null}
          <div>
            <span {...stylex.props(styles.fieldLabel)}>
              {t('provider_page.field_mcp_transport')}
            </span>
            <Segmented<'stdio' | 'http' | 'sse'>
              aria-label={t('provider_page.field_mcp_transport')}
              value={mcpModal.transport}
              onValueChange={(next) => setMcpModal((m) => ({ ...m, transport: next }))}
              options={[
                { value: 'stdio', label: 'Stdio' },
                { value: 'http', label: 'HTTP' },
                { value: 'sse', label: 'SSE' },
              ]}
            />
          </div>
          {mcpModal.transport === 'stdio' ? (
            <>
              <div>
                <span {...stylex.props(styles.fieldLabel)}>
                  {t('provider_page.field_mcp_command')}
                </span>
                <TextField
                  mono
                  value={mcpModal.command}
                  onChange={(e) => setMcpModal((m) => ({ ...m, command: e.target.value }))}
                  placeholder={t('provider_page.mcp_command_placeholder')}
                />
              </div>
              <div>
                <span {...stylex.props(styles.fieldLabel)}>
                  {t('provider_page.field_mcp_args')}
                </span>
                <TextField
                  mono
                  value={mcpModal.args}
                  onChange={(e) => setMcpModal((m) => ({ ...m, args: e.target.value }))}
                  placeholder={t('provider_page.mcp_args_placeholder')}
                />
              </div>
              <div>
                <span {...stylex.props(styles.fieldLabel)}>
                  {t('provider_page.field_mcp_env')}
                </span>
                <TextArea
                  rows={3}
                  mono
                  value={mcpModal.envText}
                  onChange={(e) => setMcpModal((m) => ({ ...m, envText: e.target.value }))}
                  placeholder={t('provider_page.mcp_env_placeholder')}
                />
              </div>
            </>
          ) : (
            <>
              <div>
                <span {...stylex.props(styles.fieldLabel)}>
                  {t('provider_page.field_mcp_url')}
                </span>
                <TextField
                  mono
                  value={mcpModal.url}
                  onChange={(e) => setMcpModal((m) => ({ ...m, url: e.target.value }))}
                  placeholder={t('provider_page.mcp_url_placeholder')}
                />
              </div>
              <div>
                <span {...stylex.props(styles.fieldLabel)}>
                  {t('provider_page.field_mcp_headers')}
                </span>
                <TextArea
                  rows={3}
                  mono
                  value={mcpModal.headersText}
                  onChange={(e) => setMcpModal((m) => ({ ...m, headersText: e.target.value }))}
                  placeholder={t('provider_page.mcp_headers_placeholder')}
                />
              </div>
            </>
          )}
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
            <span style={{ fontSize: 13 }}>{t('providers.enabled')}</span>
            <ToggleSwitch
              checked={mcpModal.enabled}
              onCheckedChange={(next) => setMcpModal((m) => ({ ...m, enabled: next }))}
              aria-label={t('providers.enabled')}
            />
          </div>
        </div>
        <div {...stylex.props(styles.modalFoot)}>
          <Button
            variant="ghost"
            size="sm"
            onClick={() => setMcpModal((m) => ({ ...m, open: false }))}
          >
            {t('actions.cancel')}
          </Button>
          <Button
            variant="primary"
            size="sm"
            disabled={busyAction || !mcpModal.name.trim()}
            onClick={() => void saveMcp()}
          >
            {t('actions.save')}
          </Button>
        </div>
      </ModalDialog>
    </div>
  )
}
