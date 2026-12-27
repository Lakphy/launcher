import { isMcpApprovalUrl, editPaths, startsWithTaggedPath, pendingPath, hasPendingPath, inlineLegacyPaths, resolvePendingPath, type TransferOptions, supportsAccessMode, type PathDocument } from '@launcher/client'
import * as stylex from '@stylexjs/stylex'
import type {
  AgentSession,
  DaemonSettings,
  FileEntry,
  GoalOperation,
  MessageAttachment,
  PlanUsage,
  Project,
  ProviderKind,
  ProviderProbe,
  QueuedMessage,
  RuntimeMode,
  UserInputAnswer,
} from '@launcher/client'
import {
  composerAutocompleteRows,
  detectComposerTrigger,
  expandedComposerSubmission,
  isFastModeToggleSubmission,
  isLocalGitCommand,
  isLocalGitSubmission,
  mergeComposerCommands,
  parseGoalSubmission,
  replaceComposerTrigger,
  toggledFastServiceTier,
  webGitCommands,
  type ComposerAutocompleteRow,
} from '@/lib/composer-autocomplete'
import {
  displayPlanBalanceLabel,
  displayPlanWindowLabel,
  formatPlanBalanceValue,
  formatResetLabel,
} from '@launcher/client/quota'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { toast } from '@ui-sdk/react/toast'
import {
  useEffect,
  useMemo,
  useRef,
  useState,
  type ClipboardEvent,
  type DragEvent,
  type KeyboardEvent,
  type RefObject,
} from 'react'
import {
  useComposerCommands,
  useComposerFiles,
  type useWorkspaceGitAccess,
} from '@/hooks/use-daemon-data'
import { invalidateGitQueries, useGitOperation } from '@/hooks/use-git-operation'
import { clipboardUploads, importDaemonPathAttachment, importFiles, importHandle, pickUploadFolder } from '@/lib/attachments'
import type { DeferredDraftEdit } from '@/lib/composer-drafts'
import {
  checkoutWorkspaceBranch,
  daemonKeys,
  fetchPlanUsage,
  selectableProjects,
} from '@/lib/daemon-api'
import { daemonScopeKey } from '@/lib/connection'
import { useDaemon } from '@/lib/daemon-context'
import {
  pressEscapeStop,
  type EscapeStopArm,
} from '@/lib/escape-stop'
import type { PendingPermission, PendingUserInput } from '@/lib/event-reducer'
import { goalChipKey, useI18n } from '@/lib/i18n'
import { PathEditor } from './path-editor'
import { downloadHostPath } from '@/lib/device-transfer'
import { projectDisplayName } from '@/lib/project-presentation'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { DaemonFilePicker } from './daemon-file-picker'
import { GoalDialog } from './goal-dialog'
import { FileTypeIcon, LauncherIcon, type LauncherIconName } from './launcher-icon'
import { ModelPicker } from './model-picker'
import {
  ActionMenu,
  Button,
  FloatingPopover,
  HintTooltip,
  IconButton,
  MenuChip,
  Skeleton,
  TextField,
  type ActionMenuSection,
} from './primitives'

type ProviderProbeWithVersion = ProviderProbe & { version: string | null }

const popupEnter = stylex.keyframes({
  '0%': { opacity: 0, transform: 'translateY(4px) scale(0.98)' },
  '100%': { opacity: 1, transform: 'translateY(0) scale(1)' },
})

const styles = stylex.create({
  outer: {
    width: '100%',
    display: 'flex',
    flexDirection: 'column',
    alignItems: 'center',
    paddingInline: 20,
    flexShrink: 0,
  },
  column: {
    width: '100%',
    maxWidth: 720,
    display: 'flex',
    flexDirection: 'column',
    position: 'relative',
  },
  approvalCard: {
    marginBottom: 8,
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: colors.raised,
    padding: 14,
    display: 'flex',
    flexDirection: 'column',
    gap: 10,
  },
  approvalHead: {
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 8,
  },
  approvalTitle: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 8,
    fontSize: fonts.headline,
    fontWeight: 600,
    color: colors.text,
  },
  approvalDetail: {
    margin: 0,
    maxHeight: 92,
    overflowY: 'auto',
    padding: 8,
    borderRadius: radii.sm,
    backgroundColor: colors.inset,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    fontFamily: fonts.mono,
    fontSize: fonts.subhead,
    color: colors.textSecondary,
    whiteSpace: 'pre-wrap',
    wordBreak: 'break-word',
  },
  approvalActions: {
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'flex-end',
    gap: 6,
    flexWrap: 'wrap',
  },
  questionCard: {
    minHeight: 36,
    paddingBlock: 8,
    paddingInline: 12,
    borderRadius: radii.md,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: {
      default: colors.surface,
      ':hover': colors.overlay,
    },
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 8,
    width: '100%',
    textAlign: 'left',
    cursor: 'pointer',
    transitionProperty: 'background-color, border-color, transform',
    transitionDuration: '120ms',
    transform: {
      default: 'scale(1)',
      ':active': 'scale(0.99)',
    },
  },
  questionCardSelected: {
    borderColor: colors.accent,
    backgroundColor: colors.overlayStrong,
  },
  queueTray: {
    marginInline: 14,
    borderTopLeftRadius: radii.lg,
    borderTopRightRadius: radii.lg,
    borderTopWidth: 1,
    borderLeftWidth: 1,
    borderRightWidth: 1,
    borderBottomWidth: 0,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: colors.composer,
    paddingBlock: 4,
    paddingInline: 8,
    display: 'flex',
    flexDirection: 'column',
    gap: 2,
  },
  queueRow: {
    height: 30,
    display: 'flex',
    alignItems: 'center',
    gap: 8,
    paddingInline: 6,
    borderRadius: radii.sm,
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
    },
  },
  queueText: {
    flex: 1,
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
    fontSize: fonts.subhead,
    color: colors.textSecondary,
    textAlign: 'left',
    cursor: 'pointer',
  },
  autocompletePopup: {
    position: 'absolute',
    left: 0,
    right: 0,
    bottom: '100%',
    marginBottom: 6,
    maxHeight: 240,
    overflowY: 'auto',
    padding: 4,
    borderRadius: radii.md,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: colors.raised,
    zIndex: 30,
    animationName: popupEnter,
    animationDuration: '140ms',
    animationTimingFunction: 'cubic-bezier(0.22, 1, 0.36, 1)',
    animationFillMode: 'both',
  },
  acRow: {
    minHeight: 30,
    paddingBlock: 5,
    paddingInline: 8,
    borderRadius: radii.sm,
    display: 'flex',
    alignItems: 'center',
    gap: 8,
    width: '100%',
    textAlign: 'left',
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
    },
    cursor: 'pointer',
    transitionProperty: 'background-color',
    transitionDuration: '100ms',
  },
  acRowActive: {
    backgroundColor: colors.overlayStrong,
  },
  acLabel: {
    fontSize: fonts.body,
    color: colors.text,
    fontFamily: fonts.mono,
  },
  acDesc: {
    flex: 1,
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
    fontSize: fonts.caption,
    color: colors.textTertiary,
  },
  card: {
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: {
      default: colors.border,
      ':hover': colors.borderStrong,
      ':focus-within': colors.inputBorderFocus,
    },
    backgroundColor: colors.composer,
    paddingTop: 10,
    paddingBottom: 8,
    display: 'flex',
    flexDirection: 'column',
    transitionProperty: 'border-color',
    transitionDuration: '100ms',
  },
  cardDragOver: {
    borderColor: colors.accent,
  },
  textarea: {
    width: '100%',
    minHeight: 38,
    maxHeight: 200,
    paddingInline: 14,
    paddingBlock: 2,
    borderWidth: 0,
    backgroundColor: 'transparent',
    color: colors.text,
    fontSize: '14px',
    lineHeight: '21px',
    resize: 'none',
    outline: 'none',
    '::placeholder': {
      color: colors.textGhost,
    },
  },
  toolbar: {
    marginTop: 6,
    paddingInline: 8,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 6,
  },
  toolbarGroup: {
    display: 'flex',
    alignItems: 'center',
    gap: 3,
    flexWrap: 'wrap',
    minWidth: 0,
  },
  submitBtn: {
    width: 28,
    height: 28,
    borderRadius: radii.full,
    display: 'inline-flex',
    alignItems: 'center',
    justifyContent: 'center',
    backgroundColor: colors.inverse,
    color: colors.onInverse,
    cursor: 'pointer',
    flexShrink: 0,
    transitionProperty: 'background-color, color, opacity, transform',
    transitionDuration: '130ms',
    transitionTimingFunction: 'cubic-bezier(0.22, 1, 0.36, 1)',
    transform: {
      default: 'scale(1)',
      ':active': 'scale(0.92)',
    },
    opacity: {
      default: 1,
      ':hover': 0.9,
    },
    ':disabled': {
      backgroundColor: colors.overlayStrong,
      color: colors.textGhost,
      opacity: 1,
      cursor: 'not-allowed',
      transform: 'none',
    },
  },
  stopBtn: {
    minWidth: 28,
    height: 28,
    paddingInline: 6,
    borderRadius: radii.full,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: {
      default: colors.surface,
      ':hover': colors.dangerSoft,
    },
    color: colors.text,
    fontSize: fonts.caption,
    fontWeight: 600,
    display: 'inline-flex',
    alignItems: 'center',
    justifyContent: 'center',
    cursor: 'pointer',
    flexShrink: 0,
    transitionProperty: 'background-color, border-color, transform',
    transitionDuration: '130ms',
    transform: {
      default: 'scale(1)',
      ':active': 'scale(0.94)',
    },
  },
  workspaceFooter: {
    height: 32,
    paddingInline: 6,
    paddingTop: 4,
    paddingBottom: 6,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 8,
  },
  footerLeft: {
    display: 'flex',
    alignItems: 'center',
    gap: 4,
    minWidth: 0,
    overflow: 'hidden',
  },
  popoverList: {
    width: 300,
    maxHeight: 320,
    display: 'flex',
    flexDirection: 'column',
  },
  popoverSearch: {
    padding: 8,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
  },
  popoverScroll: {
    overflowY: 'auto',
    padding: 4,
    display: 'flex',
    flexDirection: 'column',
    gap: 2,
  },
  popoverRow: {
    minHeight: 28,
    paddingBlock: 4,
    paddingInline: 8,
    borderRadius: radii.sm,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 8,
    fontSize: fonts.body,
    color: colors.text,
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
    },
    cursor: 'pointer',
    width: '100%',
    textAlign: 'left',
    transitionProperty: 'background-color',
    transitionDuration: '100ms',
  },
  popoverRowSelected: {
    backgroundColor: colors.overlayStrong,
  },
  usagePopover: {
    width: 320,
    padding: 14,
    display: 'flex',
    flexDirection: 'column',
    gap: 12,
  },
  usageTitle: {
    fontSize: fonts.subhead,
    fontWeight: 600,
    color: colors.text,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
  },
  meterTrack: {
    height: 4,
    width: '100%',
    borderRadius: radii.full,
    backgroundColor: colors.overlayStrong,
    overflow: 'hidden',
  },
  meterFill: {
    height: '100%',
    borderRadius: radii.full,
    backgroundColor: colors.gauge,
  },
  usageRow: {
    display: 'flex',
    flexDirection: 'column',
    gap: 4,
  },
  usageRowHead: {
    display: 'flex',
    justifyContent: 'space-between',
    gap: 8,
    fontSize: fonts.caption,
    color: colors.textSecondary,
  },
  goalChip: {
    borderColor: colors.borderStrong,
    backgroundColor: colors.overlay,
    color: colors.text,
  },
})

const RUNTIME_MODES: Array<{
  value: RuntimeMode
  labelKey: string
  descKey: string
  icon: LauncherIconName
}> = [
  {
    value: 'ask',
    labelKey: 'mode.supervised',
    descKey: 'mode.supervised_description',
    icon: 'lock',
  },
  {
    value: 'autoAcceptEdits',
    labelKey: 'mode.auto_accept_edits',
    descKey: 'mode.auto_accept_edits_description',
    icon: 'pencil',
  },
  {
    value: 'auto',
    labelKey: 'mode.auto',
    descKey: 'mode.auto_description',
    icon: 'zap',
  },
  {
    value: 'fullAccess',
    labelKey: 'mode.full_access',
    descKey: 'mode.full_access_description',
    icon: 'lockOpen',
  },
]

export interface ComposerProps {
  session: AgentSession
  project: Project
  projects: Project[]
  projectlessRoot?: string | null
  cwd: string
  git: ReturnType<typeof useWorkspaceGitAccess>
  settings: DaemonSettings | undefined
  probes: Partial<Record<ProviderKind, ProviderProbeWithVersion>>
  draftText: string
  draftAttachments: MessageAttachment[]
  hasUnsavedFiles?: boolean
  isRunning: boolean
  supportsSteer: boolean
  permission?: PendingPermission
  userInput?: PendingUserInput
  modelPickerOpen: boolean
  usageOpen: boolean
  textareaRef: RefObject<HTMLTextAreaElement | null>
  onDraftChange: (text: string, attachments: MessageAttachment[], edit?: DeferredDraftEdit) => void
  onModelPickerOpenChange: (open: boolean) => void
  onUsageOpenChange: (open: boolean) => void
  onSubmit: (
    prompt: string,
    attachments: MessageAttachment[],
    providerPromptOverride?: string,
  ) => Promise<void>
  onSteer: (
    prompt: string,
    attachments: MessageAttachment[],
    providerPromptOverride?: string,
    queuedMessage?: QueuedMessage,
  ) => Promise<void>
  onCancel: () => Promise<void>
  onRemoveQueued: (messageId: string) => Promise<void>
  onUpdateSession: (patch: Partial<AgentSession>) => void
  onSelectProject: (projectId: string) => void
  onAddProject: () => void
  onCreateProjectless?: () => void
  onGoalOperation: (operation: GoalOperation) => Promise<void>
  onRespondPermission: (requestId: string, optionId: string) => Promise<void>
  onRespondUserInput: (requestId: string, answers: UserInputAnswer[]) => Promise<void>
  onOpenResumePicker: () => void
  onLocalSlashCommand?: (name: string, arg: string) => boolean
}

export function Composer({
  session,
  project,
  projects,
  projectlessRoot = null,
  cwd,
  git: { branches: branchesQuery, canReview, outsideCheckout },
  settings,
  probes,
  draftText,
  draftAttachments,
  hasUnsavedFiles = false,
  isRunning,
  supportsSteer,
  permission,
  userInput,
  modelPickerOpen,
  usageOpen,
  textareaRef,
  onDraftChange,
  onModelPickerOpenChange,
  onUsageOpenChange,
  onSubmit,
  onSteer,
  onCancel,
  onRemoveQueued,
  onUpdateSession,
  onSelectProject,
  onAddProject,
  onCreateProjectless,
  onGoalOperation,
  onRespondPermission,
  onRespondUserInput,
  onOpenResumePicker,
  onLocalSlashCommand,
}: ComposerProps) {
  const { t } = useI18n()
  const { client, config, phase, connectionCount } = useDaemon()
  const queryClient = useQueryClient()
  const fileInputRef = useRef<HTMLInputElement>(null)
  const [dragOver, setDragOver] = useState(false)
  const [submitting, setSubmitting] = useState(false)
  const steeringQueued = useRef(new Set<string>())
  const [escapeArm, setEscapeArm] = useState<EscapeStopArm | null>(null)
  const [goalDialogOpen, setGoalDialogOpen] = useState(false)
  const [daemonPickerOpen, setDaemonPickerOpen] = useState(false)
  const selection = useRef({ start: draftText.length, end: draftText.length })
  const allowMcpUrl = session.provider === 'codex' && permission && isMcpApprovalUrl(permission.detail)
  const transfers = useRef(new Map<string, { controller: AbortController; discard: () => void }>())
  const owner = useMemo(() => ({ client, connectionCount, session: session.id }), [client, connectionCount, session.id])
  const activeOwner = useRef(owner)
  activeOwner.current = owner
  const [progress, setProgress] = useState<Record<string, number>>({})
  useEffect(() => {
    const active = transfers.current
    return () => {
      for (const { controller, discard } of active.values()) {
        if (controller.signal.aborted) continue
        controller.abort()
        discard()
      }
      active.clear()
    }
  }, [client, connectionCount])
  const undo = useRef<PathDocument[]>([])
  const redo = useRef<PathDocument[]>([])
  const doc = useMemo(() => inlineLegacyPaths({ text: draftText, attachments: draftAttachments }), [draftText, draftAttachments])
  const pending = hasPendingPath(doc.attachments)
  useEffect(() => {
    selection.current = { start: draftText.length, end: draftText.length }
    undo.current = []
    redo.current = []
  }, [session.id, connectionCount])
  function cancelRemoved(next: PathDocument) {
    for (const item of doc.attachments) {
      const id = item.tag?.id
      if (!id || item.tag?.source !== 'pending' || next.attachments.some((a) => a.tag?.id === id)) continue
      transfers.current.get(id)?.controller.abort()
      // A cancelled upload has no path to restore on undo.
      undo.current = undo.current.map((snapshot) => resolvePendingPath(snapshot, id))
      redo.current = redo.current.map((snapshot) => resolvePendingPath(snapshot, id))
    }
  }
  function change(next: PathDocument) {
    undo.current = [...undo.current.slice(-99), doc]
    redo.current = []
    cancelRemoved(next)
    onDraftChange(next.text, next.attachments)
  }
  function insertPaths(load: Array<(options: TransferOptions) => Promise<MessageAttachment>>) {
    if (!load.length || activeOwner.current !== owner) return
    const input = textareaRef.current
    const position = input ? { start: input.selectionStart, end: input.selectionEnd } : selection.current
    const placeholders = load.map(() => pendingPath(crypto.randomUUID()))
    const next = editPaths(doc, position, '', placeholders)
    const end = next.attachments.find((a) => a.tag?.id === placeholders.at(-1)!.tag!.id)!.tag!.end
    selection.current = { start: end, end }
    undo.current = [...undo.current.slice(-99), doc]
    redo.current = []
    cancelRemoved(next)
    onDraftChange('', placeholders, { type: 'insertPaths', ...position })
    load.forEach(async (operation, index) => {
      const id = placeholders[index]!.tag!.id
      const controller = new AbortController()
      transfers.current.set(id, {
        controller,
        // Keep this transfer's original draft key, even after navigation.
        discard: () => onDraftChange('', [], { type: 'resolvePath', id }),
      })
      try {
        const item = await operation({
          signal: controller.signal,
          progress: (done, total) => setProgress((previous) => ({ ...previous, [id]: Math.floor(100 * done / total) })),
        })
        if (controller.signal.aborted) return
        undo.current = undo.current.map((snapshot) => resolvePendingPath(snapshot, id, item))
        redo.current = redo.current.map((snapshot) => resolvePendingPath(snapshot, id, item))
        onDraftChange('', [item], { type: 'resolvePath', id })
      } catch (cause) {
        if (!controller.signal.aborted) {
          undo.current = undo.current.map((snapshot) => resolvePendingPath(snapshot, id))
          redo.current = redo.current.map((snapshot) => resolvePendingPath(snapshot, id))
          onDraftChange('', [], { type: 'resolvePath', id })
          toast.error(cause instanceof Error ? cause.message : String(cause))
        }
      } finally {
        transfers.current.delete(id)
        setProgress((previous) => {
          const rest = { ...previous }
          delete rest[id]
          return rest
        })
      }
    })
  }
  const [acState, setAcState] = useState<{ key: string; index: number }>({ key: '', index: 0 })
  const [cursorPos, setCursorPos] = useState(0)
  const [historyIndex, setHistoryIndex] = useState<number | null>(null)
  const [projectSearch, setProjectSearch] = useState('')
  const [projectPopoverOpen, setProjectPopoverOpen] = useState(false)
  const [branchPicker, setBranchPicker] = useState<{
    sessionId: string
    cwd: string
    connectionCount: number
    search: string
  } | null>(null)

  const branchSnapshot = branchesQuery.data
  const hasCheckout = Boolean(branchSnapshot)
  const { busy: gitBusy, run: runGit } = useGitOperation(client, branchSnapshot?.repository ?? cwd)
  const branchDisabled = phase !== 'connected' || !client || !config || !hasCheckout || gitBusy || isRunning
  const branchPopoverOpen = branchPicker?.sessionId === session.id && branchPicker.cwd === cwd &&
    branchPicker.connectionCount === connectionCount
  const branchSearch = branchPopoverOpen ? branchPicker.search : ''
  const filesQuery = useComposerFiles(draftText.includes('@') ? cwd : undefined)
  const commandsQuery = useComposerCommands(
    session.provider,
    draftText.trimStart().startsWith('/') ? cwd : undefined,
  )

  const userHistory = useMemo(
    () => [
      ...(session.queued_messages ?? [])
        .map((m) => ({ text: m.display_content ?? m.content, attachments: m.attachments ?? [] }))
        .filter((m) => m.text || m.attachments.length)
        .reverse(),
      ...session.messages
        .filter((m) => m.role === 'user')
        .map((m) => ({ text: m.display_content ?? m.content, attachments: m.attachments ?? [] }))
        .filter((m) => m.text || m.attachments.length)
        .reverse(),
    ],
    [session.messages, session.queued_messages],
  )
  const historySavedDraftRef = useRef<PathDocument>({ text: '', attachments: [] })
  const [acDismissedKey, setAcDismissedKey] = useState<string | null>(null)

  // Auto-resize textarea height
  useEffect(() => {
    const el = textareaRef.current
    if (!el) return
    el.style.height = 'auto'
    el.style.height = `${Math.min(200, Math.max(38, el.scrollHeight))}px`
  }, [draftText, textareaRef])

  // Clear armed double-Escape after 3s
  useEffect(() => {
    if (!escapeArm) return
    const timer = window.setTimeout(() => setEscapeArm(null), 3_100)
    return () => window.clearTimeout(timer)
  }, [escapeArm])

  const acTrigger = useMemo(
    () => detectComposerTrigger(draftText, cursorPos),
    [draftText, cursorPos],
  )

  const mergedCommands = useMemo(
    () => mergeComposerCommands(
      commandsQuery.data ?? [],
      session.available_commands ?? [],
      undefined,
      webGitCommands,
    ),
    [commandsQuery.data, session.available_commands],
  )

  // Preserve provider commands with the same name, and keep the full catalog
  // for handling explicitly typed local commands without forwarding them.
  const suggestions = useMemo(() => hasCheckout ? mergedCommands : mergedCommands.filter(
    (command) => !isLocalGitCommand(command) || (command.name === 'diff' && canReview),
  ), [hasCheckout, mergedCommands, canReview])
  const acKey = acTrigger ? `${acTrigger.kind}:${acTrigger.start}:${acTrigger.query}` : ''
  const acItems = useMemo<ComposerAutocompleteRow[]>(() => {
    if (!acTrigger || acDismissedKey === acKey) return []
    const files: FileEntry[] = filesQuery.data ?? []
    return composerAutocompleteRows(acTrigger, suggestions, files).slice(0, 30)
  }, [acTrigger, acDismissedKey, acKey, filesQuery.data, suggestions])

  const acIndex = acState.key === acKey ? acState.index : 0
  const setAcIndex = (updater: number | ((prev: number) => number)) =>
    setAcState((prev) => {
      const current = prev.key === acKey ? prev.index : 0
      const next = typeof updater === 'function' ? updater(current) : updater
      return { key: acKey, index: next }
    })

  const activeProbe = probes[session.provider]
  const activeModel = useMemo(() => {
    const defaultModel = activeProbe?.models.find((m) => m.is_default)
    return session.model
      ? (activeProbe?.models.find((m) => m.id === session.model) ?? defaultModel ?? null)
      : (defaultModel ?? null)
  }, [activeProbe, session.model])

  const providerLocked = session.messages.length > 0 || session.turns.length > 0
  const hasDraft = Boolean(draftText.trim() || draftAttachments.length > 0)

  function setBranchPopoverOpen(open: boolean) {
    if (open && branchDisabled) return
    if (open && branchesQuery.isStale && !branchesQuery.isFetching) void branchesQuery.refetch()
    setBranchPicker(open ? { sessionId: session.id, cwd, connectionCount, search: '' } : null)
  }

  function handleLocalSlashCommand(prompt: string, fromAutocomplete = false): boolean {
    const split = prompt.trim().match(/^\/(\S+)(?:\s+([\s\S]*))?$/u)
    if (!split) return false
    const name = split[1]!.toLowerCase()
    const args = (split[2] ?? '').trim()
    if (webGitCommands.has(name)) {
      if (args || name !== split[1]) return false
      // Discovery may still be showing a previous branch's project commands.
      // Never dispatch a stale local alias while a new catalog is pending.
      const reported = session.available_commands?.some((command) => command.name === name)
      if (!reported && (!commandsQuery.data || commandsQuery.isFetching || commandsQuery.isError)) {
        if (phase !== 'connected') {
          toast(t('web.daemon_connection_closed'))
        } else {
          if (commandsQuery.isError && !commandsQuery.isFetching) void commandsQuery.refetch()
          toast(t('composer.loading_suggestions'))
        }
        return true
      }
      if (!isLocalGitSubmission(prompt, mergedCommands)) return false
      if (!(name === 'diff' ? canReview : hasCheckout)) {
        toast(t('commands.git_unavailable'))
        return true
      }
      if (name === 'branch') {
        if (branchDisabled) {
          toast(t(gitBusy ? 'repositories.busy' : 'commands.branch_unavailable'))
          return true
        }
        setBranchPopoverOpen(true)
      } else if (!onLocalSlashCommand?.(name, args)) {
        return false
      }
    } else if (fromAutocomplete || !onLocalSlashCommand?.(name, args)) {
      return false
    }
    onDraftChange('', draftAttachments)
    return true
  }

  function applyAutocomplete(item: ComposerAutocompleteRow) {
    if (!acTrigger) return
    const next = replaceComposerTrigger(draftText, acTrigger, item)
    if (item.kind === 'command' && handleLocalSlashCommand(next.text, true)) return
    const nextDoc = editPaths(doc, { start: acTrigger.start, end: cursorPos }, next.text.slice(acTrigger.start, next.cursor))
    change(nextDoc)
    selection.current = { start: next.cursor, end: next.cursor }
    setCursorPos(next.cursor)
    window.requestAnimationFrame(() => {
      textareaRef.current?.focus()
      textareaRef.current?.setSelectionRange(next.cursor, next.cursor)
    })
  }

  function handleFilesUpload(fileList: FileList | File[]) {
    if (!client) return
    insertPaths(Array.from(fileList, (file) => async (options) => (await importFiles(client, [file], options))[0]!))
  }

  function insertClipboard(data: DataTransfer) {
    if (!client) return false
    const uploads = clipboardUploads(client, data)
    if (!uploads.length) return false
    insertPaths(uploads)
    return true
  }

  function handlePaste(event: ClipboardEvent<HTMLTextAreaElement>) {
    if (insertClipboard(event.clipboardData)) event.preventDefault()
  }

  function handleDrop(event: DragEvent<HTMLDivElement>) {
    event.preventDefault()
    setDragOver(false)
    insertClipboard(event.dataTransfer)
  }

  function canSteerQueued(message: QueuedMessage) {
    if (phase !== 'connected' || session.status === 'connecting' || session.status === 'failed') return false
    return session.status !== 'idle' || session.queued_messages?.[0]?.id === message.id
  }

  async function steerQueued(message: QueuedMessage) {
    // The daemon moves this exact row on receipt. A separate removal can
    // lose the message if the connection drops before the steer arrives.
    if (!canSteerQueued(message) || steeringQueued.current.has(message.id)) return
    steeringQueued.current.add(message.id)
    try {
      await onSteer(
        message.display_content ?? message.content,
        message.attachments ?? [],
        message.content,
        message,
      )
    } catch (cause) {
      toast.error(cause instanceof Error ? cause.message : String(cause))
    } finally {
      steeringQueued.current.delete(message.id)
    }
  }

  async function triggerSend(mode: 'send' | 'steer' = 'send') {
    if (pending) return
    const trimmed = doc.text.trim()
    if (mode === 'steer' && !trimmed && draftAttachments.length === 0 && isRunning && supportsSteer) {
      const oldest = (session.queued_messages ?? [])[0]
      if (oldest) await steerQueued(oldest)
      return
    }
    if ((!trimmed && draftAttachments.length === 0) || submitting) return

    // Local slash commands matching desktop behavior
    const local = !doc.attachments.length
    if (local && trimmed === '/resume') {
      onDraftChange('', draftAttachments)
      onOpenResumePicker()
      return
    }

    const goalCmd = local && parseGoalSubmission(session.provider, trimmed, mergedCommands)
    if (goalCmd) {
      onDraftChange('', draftAttachments)
      if (goalCmd.kind === 'show' || goalCmd.kind === 'edit') {
        setGoalDialogOpen(true)
      } else if (goalCmd.kind === 'clear') {
        await onGoalOperation({ kind: 'clear' })
      } else if (goalCmd.kind === 'pause') {
        if (session.thread_goal) {
          await onGoalOperation({ kind: 'set', objective: null, status: 'paused', replace: false })
        }
      } else if (goalCmd.kind === 'resume') {
        if (session.thread_goal) {
          await onGoalOperation({ kind: 'set', objective: null, status: 'active', replace: false })
        }
      } else if (goalCmd.kind === 'set') {
        if (
          session.thread_goal &&
          session.thread_goal.status !== 'complete' &&
          session.thread_goal.status !== 'budgetLimited'
        ) {
          setGoalDialogOpen(true)
        } else {
          await onGoalOperation({
            kind: 'set',
            objective: goalCmd.objective,
            status: 'active',
            replace: Boolean(session.thread_goal),
          })
        }
      }
      return
    }

    if (local && isFastModeToggleSubmission(session.provider, trimmed, mergedCommands)) {
      onDraftChange('', draftAttachments)
      const nextTier = toggledFastServiceTier(
        session.service_tier,
        activeModel?.service_tiers ?? [],
      )
      if (!nextTier) {
        toast(t('commands.fast_unavailable'))
        return
      }
      onUpdateSession({ service_tier: nextTier })
      toast(nextTier !== 'default' ? t('commands.fast_enabled') : t('commands.fast_disabled'))
      return
    }

    if (local && trimmed.startsWith('/') && handleLocalSlashCommand(trimmed)) return

    const expanded = startsWithTaggedPath(doc.text, doc.attachments) ? null : expandedComposerSubmission(session.provider, trimmed, mergedCommands)
    const providerPromptOverride =
      expanded !== null
        ? [
            expanded,
            doc.attachments.filter((attachment) => !attachment.tag).map((attachment) => `@${attachment.mention}`).join(' '),
          ]
            .filter(Boolean)
            .join(' ')
        : undefined

    setSubmitting(true)
    const attachmentsToSend = doc.attachments
    undo.current = []
    redo.current = []
    onDraftChange('', [])
    setHistoryIndex(null)
    try {
      if (mode === 'steer' && isRunning && supportsSteer) {
        await onSteer(doc.text, attachmentsToSend, providerPromptOverride)
      } else {
        await onSubmit(doc.text, attachmentsToSend, providerPromptOverride)
      }
    } catch (cause) {
      onDraftChange(doc.text, attachmentsToSend, { type: 'restore' })
      toast.error(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setSubmitting(false)
    }
  }

  function handleKeyDown(event: KeyboardEvent<HTMLTextAreaElement | HTMLDivElement>) {
    if (event.nativeEvent.isComposing) return
    if (event.key.toLowerCase() === 'z' && (event.ctrlKey || event.metaKey)) {
      const stack = event.shiftKey ? redo.current : undo.current
      const destination = event.shiftKey ? undo.current : redo.current
      if (stack.length && (doc.attachments.length || stack.at(-1)?.attachments.length)) {
        event.preventDefault()
        destination.push(doc)
        const restored = stack.pop()!
        cancelRemoved(restored)
        onDraftChange(restored.text, restored.attachments)
        return
      }
    }
    if (acItems.length > 0) {
      if (event.key === 'ArrowDown' || (event.ctrlKey && event.key.toLowerCase() === 'n')) {
        event.preventDefault()
        setAcIndex((i) => (i + 1) % acItems.length)
        return
      }
      if (event.key === 'ArrowUp' || (event.ctrlKey && event.key.toLowerCase() === 'p')) {
        event.preventDefault()
        setAcIndex((i) => (i - 1 + acItems.length) % acItems.length)
        return
      }
      if (event.key === 'Tab' || (event.key === 'Enter' && !event.shiftKey)) {
        event.preventDefault()
        applyAutocomplete(acItems[acIndex]!)
        return
      }
      if (event.key === 'Escape') {
        event.preventDefault()
        setAcDismissedKey(acKey)
        return
      }
    }

    if (event.key === 'Escape' && isRunning) {
      event.preventDefault()
      const decision = pressEscapeStop(escapeArm, session.id, Date.now())
      if (decision.type === 'stop') {
        setEscapeArm(null)
        void onCancel()
      } else {
        setEscapeArm(decision.arm)
      }
      return
    }

    if (event.key === 'Enter' && !event.shiftKey && !event.nativeEvent.isComposing) {
      event.preventDefault()
      const wantSteer = (event.metaKey || event.ctrlKey) && isRunning && supportsSteer
      void triggerSend(wantSteer ? 'steer' : 'send')
      return
    }

    // Prompt history recall on Up/Down when empty or already navigating history
    const target = event.currentTarget
    const { start, end } = 'selectionStart' in target ? { start: target.selectionStart, end: target.selectionEnd } : selection.current
    const atStart = start === 0 && end === 0
    const atEnd =
      start === draftText.length && end === draftText.length
    if (
      event.key === 'ArrowUp' &&
      userHistory.length > 0 &&
      (historyIndex !== null ? atStart || atEnd : !draftText)
    ) {
      event.preventDefault()
      if (historyIndex === null) {
        historySavedDraftRef.current = doc
      }
      const nextIdx = historyIndex === null ? 0 : Math.min(userHistory.length - 1, historyIndex + 1)
      setHistoryIndex(nextIdx)
      onDraftChange(userHistory[nextIdx]!.text, userHistory[nextIdx]!.attachments)
    } else if (event.key === 'ArrowDown' && historyIndex !== null && (atStart || atEnd)) {
      event.preventDefault()
      if (historyIndex === 0) {
        setHistoryIndex(null)
        onDraftChange(historySavedDraftRef.current.text, historySavedDraftRef.current.attachments)
      } else {
        const nextIdx = historyIndex - 1
        setHistoryIndex(nextIdx)
        onDraftChange(userHistory[nextIdx]!.text, userHistory[nextIdx]!.attachments)
      }
    }
  }

  const traitsSections = useMemo<ActionMenuSection[]>(() => {
    const sections: ActionMenuSection[] = []
    const efforts = activeModel?.reasoning_efforts ?? []
    if (efforts.length > 0) {
      sections.push({
        id: 'reasoning',
        label: t('composer.reasoning'),
        items: efforts.map((effort) => ({
          id: `effort:${effort.id}`,
          label: effort.label,
          selected:
            (session.reasoning_effort ?? activeModel?.default_reasoning_effort) === effort.id,
          onSelect: () => onUpdateSession({ reasoning_effort: effort.id }),
        })),
      })
    }
    const tiers = activeModel?.service_tiers ?? []
    if (tiers.length > 0) {
      const hasDefault = tiers.some((tier) => tier.id === 'default')
      const allTiers = hasDefault
        ? tiers
        : [{ id: 'default', label: t('common.default'), description: null }, ...tiers]
      sections.push({
        id: 'tier',
        label: t('composer.service_tier'),
        items: allTiers.map((tier) => ({
          id: `tier:${tier.id}`,
          label: tier.label,
          icon: tier.id === 'fast' ? 'zap' : undefined,
          selected: (session.service_tier ?? 'default') === tier.id,
          onSelect: () => onUpdateSession({ service_tier: tier.id }),
        })),
      })
    }
    const windows = activeModel?.context_windows ?? []
    if (windows.length > 0) {
      sections.push({
        id: 'window',
        label: t('composer.context_window'),
        items: windows.map((w) => ({
          id: `window:${w.id}`,
          label: w.label,
          selected:
            (session.context_window ?? activeModel?.default_context_window) === w.id,
          onSelect: () => onUpdateSession({ context_window: w.id }),
        })),
      })
    }
    return sections
  }, [activeModel, session.reasoning_effort, session.service_tier, session.context_window, onUpdateSession, t])

  const accessSections = useMemo<ActionMenuSection[]>(
    () => [
      {
        id: 'access',
        items: RUNTIME_MODES.filter((m) => supportsAccessMode(session.provider, m.value)).map((m) => ({
          id: m.value,
          label: t(m.labelKey),
          description: t(m.descKey),
          icon: m.icon,
          selected: session.runtime_mode === m.value,
          onSelect: () => onUpdateSession({ runtime_mode: m.value }),
        })),
      },
    ],
    [session.provider, session.runtime_mode, onUpdateSession, t],
  )

  const currentAccessMeta =
    RUNTIME_MODES.find((m) => m.value === session.runtime_mode) ?? RUNTIME_MODES[3]

  const projectOptions = useMemo(() => {
    const list = selectableProjects(projects, project)
    const q = projectSearch.trim().toLowerCase()
    if (!q) return list
    return list.filter((p) => p.name.toLowerCase().includes(q) || p.path.toLowerCase().includes(q))
  }, [projects, project, projectSearch])

  const rawBranches = branchSnapshot?.branches
  const isPlannedNewWorktree = session.workspace?.kind === 'newWorktree'
  // While detection is pending or failed, keep an explicit way to cancel a
  // previous plan without offering to create a new worktree.
  const showWorkspaceMenu = hasCheckout || (isPlannedNewWorktree && !outsideCheckout)
  const needsSave = hasUnsavedFiles && !isPlannedNewWorktree
  const checkoutDisabled = branchDisabled || needsSave || branchesQuery.isFetching || branchesQuery.isError
  const currentBranch = session.workspace?.kind === 'newWorktree'
    ? session.workspace.baseBranch ?? branchSnapshot?.default_branch ?? branchSnapshot?.current
    : branchSnapshot?.current
  const branchLabel = currentBranch ?? (
    branchSnapshot?.detached_head
      ? `${t('branches.detached_head')} · ${branchSnapshot.detached_head}`
      : t('branches.choose')
  )

  const filteredBranches = useMemo(() => {
    const list = rawBranches ?? []
    const q = branchSearch.trim().toLowerCase()
    if (!q) return list
    return list.filter((b) => b.name.toLowerCase().includes(q))
  }, [rawBranches, branchSearch])

  const queuedMessages = session.queued_messages ?? []
  const isStopArmed = Boolean(escapeArm && escapeArm.target === session.id)

  async function handleCheckoutBranch(name: string, create = false) {
    if (!client || !config || !branchSnapshot || checkoutDisabled) return
    if (!create && name === currentBranch && !isPlannedNewWorktree) {
      setBranchPopoverOpen(false)
      return
    }
    if (isPlannedNewWorktree) {
      onUpdateSession({ workspace: { kind: 'newWorktree', baseBranch: name } })
      setBranchPopoverOpen(false)
      return
    }
    try {
      const scopeKey = daemonScopeKey(config)
      await runGit(async () => {
        try {
          const snapshot = await checkoutWorkspaceBranch(client, cwd, name, create, branchSnapshot.repository)
          queryClient.setQueryData(daemonKeys.workspace(scopeKey, cwd), snapshot)
        } finally {
          await invalidateGitQueries(queryClient, scopeKey, cwd, true, branchSnapshot.repository)
        }
      })
      setBranchPicker((picker) => picker === branchPicker ? null : picker)
      toast.success(t(create ? 'branches.created' : 'branches.switched', { branch: name }))
    } catch (cause) {
      const busy = cause instanceof Error && cause.message.includes('Git operation already in progress')
      toast.error(t(busy ? 'repositories.busy' : 'branches.failed'))
    }
  }

  return (
    <div {...stylex.props(styles.outer)}>
      <div {...stylex.props(styles.column)}>
        {session.provider_cursor && session.provider_instance_id && activeProbe?.instance_id &&
          session.provider_instance_id !== activeProbe.instance_id ? (
            <div role="status">
              {t('provider_page.instance_changed', {
                old: session.provider_instance_id.slice(0, 8),
                current: activeProbe.instance_id.slice(0, 8),
              })}
            </div>
          ) : null}
        {permission ? (
          <div {...stylex.props(styles.approvalCard)} role="alertdialog" aria-label={permission.title}>
            <div {...stylex.props(styles.approvalHead)}>
              <span {...stylex.props(styles.approvalTitle)}>
                <LauncherIcon name="alert" size="sm" />
                <span>{permission.title}</span>
              </span>
            </div>
            {permission.detail ? (
              <pre {...stylex.props(styles.approvalDetail)}>
                {allowMcpUrl && permission.options.some((option) => option.id === 'confirmMcpUrl') ? (
                  <a href={permission.detail} target="_blank" rel="noopener noreferrer">{permission.detail}</a>
                ) : permission.detail}
              </pre>
            ) : null}
            <div {...stylex.props(styles.approvalActions)}>
              {permission.options.filter((opt) => opt.id !== 'confirmMcpUrl' || allowMcpUrl).map((opt) => (
                <Button
                  key={opt.id}
                  variant={opt.allow ? 'primary' : 'secondary'}
                  size="sm"
                  onClick={() => void onRespondPermission(permission.requestId, opt.id)}
                >
                  {opt.label}
                </Button>
              ))}
            </div>
          </div>
        ) : null}

        {userInput ? (
          <UserInputCard
            key={userInput.requestId}
            userInput={userInput}
            canCancel={session.provider === 'codex'}
            onSubmit={(answers) => void onRespondUserInput(userInput.requestId, answers)}
          />
        ) : null}

        {queuedMessages.length > 0 ? (
          <div {...stylex.props(styles.queueTray)}>
            {queuedMessages.map((msg) => {
              const queueLabel =
                (msg.display_content ?? msg.content).trim() ||
                (msg.attachments ?? []).map((a) => a.name).join(', ')
              return (
                <div key={msg.id} {...stylex.props(styles.queueRow)}>
                  <LauncherIcon name="queue" size="xs" />
                  <button
                    type="button"
                    onClick={() => {
                      onDraftChange(
                        msg.display_content ?? msg.content,
                        msg.attachments ?? [],
                      )
                      void onRemoveQueued(msg.id)
                      textareaRef.current?.focus()
                    }}
                    {...stylex.props(styles.queueText)}
                  >
                    {queueLabel}
                  </button>
                  {supportsSteer ? (
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={!canSteerQueued(msg)}
                      onClick={() => void steerQueued(msg)}
                    >
                      {t(session.status === 'idle' ? 'actions.send' : 'composer.steer')}
                    </Button>
                  ) : null}
                  <IconButton
                    icon="trash"
                    size="xs"
                    aria-label={t('actions.remove')}
                    onClick={() => void onRemoveQueued(msg.id)}
                  />
                </div>
              )
            })}
          </div>
        ) : null}

        {acItems.length > 0 ? (
          <div {...stylex.props(styles.autocompletePopup)} role="listbox">
            {acItems.map((item, idx) => {
              const key =
                item.kind === 'command' ? `cmd:${item.command.name}` : `file:${item.file.path}`
              const label =
                item.kind === 'command' ? `/${item.command.name}` : item.file.path
              const description =
                item.kind === 'command' ? item.command.description : undefined
              return (
                <button
                  key={key}
                  type="button"
                  role="option"
                  aria-selected={idx === acIndex}
                  onMouseEnter={() => setAcIndex(idx)}
                  onMouseDown={(e) => {
                    e.preventDefault()
                    applyAutocomplete(item)
                  }}
                  {...stylex.props(styles.acRow, idx === acIndex && styles.acRowActive)}
                >
                  {item.kind === 'file' ? (
                    <FileTypeIcon path={item.file.path} size="xs" />
                  ) : (
                    <LauncherIcon name="slash" size="xs" />
                  )}
                  <span {...stylex.props(styles.acLabel)}>{label}</span>
                  {description ? <span {...stylex.props(styles.acDesc)}>{description}</span> : null}
                </button>
              )
            })}
          </div>
        ) : null}

        <div
          {...stylex.props(styles.card, dragOver && styles.cardDragOver)}
          onDragOver={(e) => {
            e.preventDefault()
            setDragOver(true)
          }}
          onDragLeave={() => setDragOver(false)}
          onDrop={handleDrop}
        >
          {doc.attachments.length ? (
            <PathEditor
              doc={doc} progress={progress} selection={selection} onChange={change} onKeyDown={handleKeyDown}
              onFiles={insertClipboard} onCursor={setCursorPos}
              onOpen={(item) => {
                if (item.tag?.source === 'pending') change(editPaths(doc, item.tag, ''))
                else if (client) void downloadHostPath(client, item.path, item.is_dir).catch((cause) => toast.error(String(cause)))
              }}
              {...stylex.props(styles.textarea)}
            />
          ) : (
          <textarea
            ref={textareaRef}
            rows={1}
            value={draftText}
            onChange={(e) => {
              onDraftChange(e.target.value, draftAttachments)
              setCursorPos(e.target.selectionStart ?? e.target.value.length)
            }}
            onClick={(e) => setCursorPos(e.currentTarget.selectionStart ?? 0)}
            onKeyUp={(e) => setCursorPos(e.currentTarget.selectionStart ?? 0)}
            onKeyDown={handleKeyDown}
            onPaste={handlePaste}
            placeholder={
              isRunning ? t('composer.queue_placeholder') : t('composer.placeholder')
            }
            {...stylex.props(styles.textarea)}
          />
          )}

          <div {...stylex.props(styles.toolbar)}>
            <div {...stylex.props(styles.toolbarGroup)}>
              <ModelPicker
                open={modelPickerOpen}
                onOpenChange={onModelPickerOpenChange}
                provider={session.provider}
                modelId={session.model ?? null}
                providerLocked={providerLocked}
                disabled={isRunning}
                settings={settings}
                probes={probes}
                onSelect={(nextProvider, nextModel) => {
                  const providerChanged = nextProvider !== session.provider
                  const modelChanged = nextModel !== session.model
                  onUpdateSession({
                    provider: nextProvider,
                    model: nextModel,
                    ...(providerChanged || modelChanged
                      ? {
                          reasoning_effort: null,
                          service_tier: null,
                          context_window: null,
                        }
                      : {}),
                    ...(providerChanged
                      ? { agent_preset: null, available_commands: [] }
                      : {}),
                  })
                }}
              />

              {traitsSections.length > 0 ? (
                <ActionMenu
                  side="top"
                  sections={traitsSections}
                  trigger={
                    <MenuChip>
                      {(activeModel?.service_tiers ?? []).some(
                        (tier) =>
                          tier.id === session.service_tier &&
                          (tier.id === 'fast' ||
                            tier.id === 'priority' ||
                            tier.label.toLowerCase() === 'fast'),
                      ) ? (
                        <LauncherIcon name="zap" size="xs" />
                      ) : null}
                      <span>
                        {(() => {
                          const effId =
                            session.reasoning_effort ?? activeModel?.default_reasoning_effort
                          const effLabel =
                            activeModel?.reasoning_efforts.find((o) => o.id === effId)?.label ??
                            effId
                          const cwId = session.context_window
                          const cwOpt =
                            cwId && cwId !== activeModel?.default_context_window
                              ? activeModel?.context_windows.find((w) => w.id === cwId)
                              : undefined
                          const parts = [effLabel, cwOpt?.label].filter(Boolean)
                          return parts.length > 0 ? parts.join(' · ') : t('composer.options')
                        })()}
                      </span>
                      <LauncherIcon name="chevronDown" size="xs" />
                    </MenuChip>
                  }
                />
              ) : null}

              <ActionMenu
                side="top"
                sections={accessSections}
                trigger={
                  <MenuChip>
                    <LauncherIcon name={currentAccessMeta.icon} size="xs" />
                    <span>{t(currentAccessMeta.labelKey)}</span>
                    <LauncherIcon name="chevronDown" size="xs" />
                  </MenuChip>
                }
              />

              {session.thread_goal ? (
                <MenuChip
                  xstyle={styles.goalChip}
                  onClick={() => setGoalDialogOpen(true)}
                >
                  <LauncherIcon name="target" size="xs" />
                  <span>{t(goalChipKey(session.thread_goal.status))}</span>
                </MenuChip>
              ) : null}

              <ActionMenu
                side="top"
                sections={[
                  {
                    items: [
                      {
                        id: 'upload',
                        label: t('composer.upload_files'),
                        icon: 'paperclip',
                        onSelect: () => fileInputRef.current?.click(),
                      },
                      {
                        id: 'upload-folder',
                        label: t('composer.upload_folder'),
                        icon: 'folder',
                        onSelect: () => {
                          if (!client) return
                          void pickUploadFolder().then((directory) => {
                            insertPaths([(options) => importHandle(client, directory, options)])
                          }).catch((cause) => {
                            if (cause?.name !== 'AbortError') toast.error(String(cause))
                          })
                        },
                      },
                      {
                        id: 'daemon-path',
                        label: t('composer.attach_daemon_path'),
                        icon: 'folder',
                        onSelect: () => setDaemonPickerOpen(true),
                      },
                    ],
                  },
                ]}
                trigger={
                  <IconButton
                    icon="paperclip"
                    size="md"
                    aria-label={t('composer.attach')}
                  />
                }
              />
              <input
                ref={fileInputRef}
                type="file"
                multiple
                hidden
                onChange={(e) => {
                  if (e.target.files) void handleFilesUpload(e.target.files)
                  e.target.value = ''
                }}
              />
            </div>

            <div {...stylex.props(styles.toolbarGroup)}>
              {isRunning ? (
                <>
                  {hasDraft ? (
                    <HintTooltip label={t('composer.queue_message')} side="top">
                      <button
                        disabled={pending}
                        type="button"
                        onClick={() => void triggerSend()}
                        {...stylex.props(styles.submitBtn)}
                      >
                        <LauncherIcon name="arrowUp" size="sm" />
                      </button>
                    </HintTooltip>
                  ) : null}
                  <button
                    type="button"
                    aria-label={t('actions.stop')}
                    onClick={() => void onCancel()}
                    {...stylex.props(styles.stopBtn)}
                  >
                    {isStopArmed ? 'Esc' : <LauncherIcon name="stopFilled" size="xs" />}
                  </button>
                </>
              ) : (
                <button
                  type="button"
                  aria-label={t('actions.send')}
                  disabled={!hasDraft || submitting || pending}
                  onClick={() => void triggerSend()}
                  {...stylex.props(styles.submitBtn)}
                >
                  <LauncherIcon
                    name={submitting ? 'loaderCircle' : 'arrowUp'}
                    size="sm"
                    spin={submitting}
                  />
                </button>
              )}
            </div>
          </div>
        </div>

        <div {...stylex.props(styles.workspaceFooter)}>
          <div {...stylex.props(styles.footerLeft)}>
            <FloatingPopover
              open={projectPopoverOpen}
              onOpenChange={setProjectPopoverOpen}
              side="top"
              align="start"
              radius="lg"
              trigger={
                <MenuChip active={projectPopoverOpen}>
                  <LauncherIcon name="folder" size="xs" />
                  <span style={{ maxWidth: 140, overflow: 'hidden', textOverflow: 'ellipsis' }}>
                    {projectDisplayName(project, t('project.none'), projectlessRoot)}
                  </span>
                  <LauncherIcon name="chevronDown" size="xs" />
                </MenuChip>
              }
            >
              <div {...stylex.props(styles.popoverList)}>
                <div {...stylex.props(styles.popoverSearch)}>
                  <TextField
                    size="compact"
                    leadingIcon="search"
                    value={projectSearch}
                    onChange={(e) => setProjectSearch(e.target.value)}
                    placeholder={t('project.search')}
                  />
                </div>
                <div {...stylex.props(styles.popoverScroll)}>
                  {projectOptions.map((item) => (
                    <button
                      key={item.id}
                      type="button"
                      onClick={() => {
                        setProjectPopoverOpen(false)
                        onSelectProject(item.id)
                      }}
                      {...stylex.props(
                        styles.popoverRow,
                        item.id === project.id && styles.popoverRowSelected,
                      )}
                    >
                      <span style={{ overflow: 'hidden', textOverflow: 'ellipsis' }}>
                        {projectDisplayName(item, t('project.none'), projectlessRoot)}
                      </span>
                      {item.id === project.id ? <LauncherIcon name="check" size="xs" /> : null}
                    </button>
                  ))}
                  <button
                    type="button"
                    onClick={() => {
                      setProjectPopoverOpen(false)
                      onAddProject()
                    }}
                    {...stylex.props(styles.popoverRow)}
                  >
                    <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                      <LauncherIcon name="folderNew" size="sm" />
                      <span>{t('sidebar.add_project')}</span>
                    </span>
                  </button>
                  {onCreateProjectless ? (
                    <button
                      type="button"
                      onClick={() => {
                        setProjectPopoverOpen(false)
                        onCreateProjectless()
                      }}
                      {...stylex.props(styles.popoverRow)}
                    >
                      <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                        <LauncherIcon name="x" size="sm" />
                        <span>{t('project.none')}</span>
                      </span>
                    </button>
                  ) : null}
                </div>
              </div>
            </FloatingPopover>

            {showWorkspaceMenu && !providerLocked && !isRunning && session.workspace?.kind !== 'worktree' ? (
              <ActionMenu
                side="top"
                sections={[
                  {
                    items: [
                      {
                        id: 'local',
                        label: t('workspace.local'),
                        icon: 'laptop',
                        selected: !isPlannedNewWorktree,
                        onSelect: () => onUpdateSession({ workspace: { kind: 'local' } }),
                      },
                      {
                        id: 'worktree',
                        label: t('workspace.new_worktree'),
                        icon: 'gitBranch',
                        selected: isPlannedNewWorktree,
                        disabled: !hasCheckout,
                        onSelect: () => onUpdateSession({ workspace: { kind: 'newWorktree' } }),
                      },
                    ],
                  },
                ]}
                trigger={
                  <MenuChip>
                    <LauncherIcon
                      name={isPlannedNewWorktree ? 'gitBranch' : 'laptop'}
                      size="xs"
                    />
                    <span>
                      {isPlannedNewWorktree
                        ? t('workspace.new_worktree')
                        : t('workspace.local')}
                    </span>
                  </MenuChip>
                }
              />
            ) : null}

            {branchSnapshot ? (
              <FloatingPopover
                open={branchPopoverOpen}
                onOpenChange={setBranchPopoverOpen}
                side="top"
                align="start"
                radius="lg"
                trigger={
                  <MenuChip active={branchPopoverOpen} disabled={branchDisabled}>
                    <LauncherIcon name="gitBranch" size="xs" />
                    <span style={{ maxWidth: 140, overflow: 'hidden', textOverflow: 'ellipsis' }}>
                      {branchLabel}
                    </span>
                  </MenuChip>
                }
              >
                <div {...stylex.props(styles.popoverList)}>
                  <div {...stylex.props(styles.popoverSearch)}>
                    <TextField
                      size="compact"
                      leadingIcon="search"
                      value={branchSearch}
                      disabled={branchDisabled}
                      onChange={(e) => setBranchPicker({
                        sessionId: session.id, cwd, connectionCount, search: e.target.value,
                      })}
                      placeholder={t('branches.search_or_create')}
                    />
                  </div>
                  {needsSave || branchesQuery.isFetching || branchesQuery.isError ? (
                    <div role="status" {...stylex.props(styles.popoverSearch)}>
                      {needsSave ? t('repositories.save_first')
                        : branchesQuery.isFetching ? t('common.loading') : t('branches.failed')}
                    </div>
                  ) : null}
                  <div {...stylex.props(styles.popoverScroll)}>
                    {!isPlannedNewWorktree &&
                    branchSearch.trim() &&
                    !(rawBranches ?? []).some((b) => b.name === branchSearch.trim()) ? (
                      <button
                        type="button"
                        disabled={checkoutDisabled}
                        onClick={() => void handleCheckoutBranch(branchSearch.trim(), true)}
                        {...stylex.props(styles.popoverRow)}
                      >
                        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                          <LauncherIcon name="plus" size="xs" />
                          <span>{t('branches.create_and_checkout')} &ldquo;{branchSearch.trim()}&rdquo;</span>
                        </span>
                      </button>
                    ) : null}
                    {filteredBranches.map((b) => {
                      const blocked = !isPlannedNewWorktree && b.checked_out_elsewhere
                      return (
                        <button
                          key={b.name}
                          type="button"
                          disabled={checkoutDisabled || blocked}
                          onClick={() => void handleCheckoutBranch(b.name, false)}
                          {...stylex.props(
                            styles.popoverRow,
                            b.name === currentBranch && styles.popoverRowSelected,
                          )}
                        >
                          <span style={{ overflow: 'hidden', textOverflow: 'ellipsis' }}>
                            {b.name}
                          </span>
                          {blocked ? <span>{t('branches.checked_out_elsewhere')}</span> : null}
                          {b.name === currentBranch ? <LauncherIcon name="check" size="xs" /> : null}
                        </button>
                      )
                    })}
                  </div>
                </div>
              </FloatingPopover>
            ) : null}
          </div>

          <UsageMeter
            open={usageOpen}
            onOpenChange={onUsageOpenChange}
            session={session}
            settings={settings}
            providerVersion={activeProbe?.version ?? null}
            instanceId={activeProbe?.instance_id ?? null}
          />
        </div>
      </div>

      <GoalDialog
        open={goalDialogOpen}
        onOpenChange={setGoalDialogOpen}
        goal={session.thread_goal ?? null}
        onSubmitOperation={onGoalOperation}
      />

      <DaemonFilePicker
        open={daemonPickerOpen}
        onOpenChange={setDaemonPickerOpen}
        mode="attachment"
        workspacePath={cwd}
        onSelect={(path) => {
          if (!client) return
          insertPaths([() => importDaemonPathAttachment(client, path)])
        }}
      />

    </div>
  )
}

function UserInputCard({
  canCancel,
  userInput,
  onSubmit,
}: {
  canCancel: boolean
  userInput: PendingUserInput
  onSubmit: (answers: UserInputAnswer[]) => void
}) {
  const { t } = useI18n()
  const [step, setStep] = useState(0)
  const [selections, setSelections] = useState<Record<string, string[]>>({})
  const [otherText, setOtherText] = useState<Record<string, string>>({})
  const question = userInput.questions[step]

  if (!question) return null
  const picked = selections[question.id] ?? []
  const custom = otherText[question.id] ?? ''

  function toggleOption(label: string) {
    if (!question.multiSelect) setOtherText((prev) => ({ ...prev, [question.id]: '' }))
    setSelections((prev) => {
      const current = prev[question.id] ?? []
      if (question.multiSelect) {
        return {
          ...prev,
          [question.id]: current.includes(label)
            ? current.filter((item) => item !== label)
            : [...current, label],
        }
      }
      return { ...prev, [question.id]: [label] }
    })
  }

  function finish() {
    const answers: UserInputAnswer[] = userInput.questions.map((q) => {
      const chosen = selections[q.id] ?? []
      const extra = otherText[q.id]?.trim()
      return {
        questionId: q.id,
        answers: extra ? (q.multiSelect ? [...chosen, extra] : [extra]) : chosen,
      }
    })
    onSubmit(answers)
  }

  return (
    <div
      {...stylex.props(styles.approvalCard)}
      role="group"
      aria-label={question.header}
      onKeyDown={(event) => {
        if (canCancel && event.key === 'Escape') {
          event.stopPropagation()
          onSubmit([])
        }
      }}
    >
      <div {...stylex.props(styles.approvalHead)}>
        <span {...stylex.props(styles.approvalTitle)}>{question.header}</span>
        <span style={{ fontSize: 11, opacity: 0.65 }}>
          {step + 1} / {userInput.questions.length}
        </span>
      </div>
      <div style={{ fontSize: 13 }}>{question.question}</div>
      <div style={{ display: 'flex', flexDirection: 'column', gap: 6, maxHeight: 240, overflowY: 'auto' }}>
        {question.options.map((opt) => {
          const active = picked.includes(opt.label)
          return (
            <button
              key={opt.label}
              type="button"
              onClick={() => toggleOption(opt.label)}
              {...stylex.props(styles.questionCard, active && styles.questionCardSelected)}
            >
              <div>
                <div style={{ fontSize: 13, fontWeight: 500 }}>{opt.label}</div>
                {opt.description ? (
                  <div style={{ fontSize: 11, opacity: 0.7 }}>{opt.description}</div>
                ) : null}
              </div>
              {active ? <LauncherIcon name="check" size="xs" /> : null}
            </button>
          )
        })}
        <TextField
          size="lg"
          value={custom}
          onChange={(event) => {
            const value = event.target.value
            setOtherText((prev) => ({ ...prev, [question.id]: value }))
            if (!question.multiSelect && value.trim()) {
              setSelections((prev) => ({ ...prev, [question.id]: [] }))
            }
          }}
          placeholder={t('user_input.other_placeholder')}
        />
      </div>
      <div {...stylex.props(styles.approvalActions)}>
        {canCancel ? (
          <Button variant="ghost" size="sm" onClick={() => onSubmit([])}>
            {t('actions.cancel')}
          </Button>
        ) : null}
        {step > 0 ? (
          <Button variant="ghost" size="sm" onClick={() => setStep((s) => s - 1)}>
            {t('actions.back')}
          </Button>
        ) : null}
        {step < userInput.questions.length - 1 ? (
          <Button
            variant="primary"
            size="sm"
            disabled={picked.length === 0 && !custom.trim()}
            onClick={() => setStep((s) => s + 1)}
          >
            {t('actions.next')}
          </Button>
        ) : (
          <Button
            variant="primary"
            size="sm"
            disabled={picked.length === 0 && !custom.trim()}
            onClick={finish}
          >
            {t('actions.submit')}
          </Button>
        )}
      </div>
    </div>
  )
}

function UsageMeter({
  open,
  onOpenChange,
  session,
  settings,
  providerVersion,
  instanceId,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  session: AgentSession
  settings: DaemonSettings | undefined
  providerVersion: string | null
  instanceId: string | null
}) {
  const { t, locale } = useI18n()
  const eastAsian = locale === 'zh-CN' || locale === 'ja'
  const { client, config } = useDaemon()
  const queryClient = useQueryClient()
  const [forcing, setForcing] = useState(false)

  const usageKey = [...daemonKeys.planUsage(daemonScopeKey(config), session.provider), instanceId]
  const planQuery = useQuery<PlanUsage | null>({
    queryKey: usageKey,
    queryFn: () =>
      fetchPlanUsage(client!, session.provider, settings!, providerVersion, false),
    enabled: open && Boolean(client && config && settings),
    staleTime: 60_000,
  })

  async function forceRefreshPlan() {
    if (!client || !config || !settings || forcing) return
    setForcing(true)
    try {
      const fresh = await fetchPlanUsage(client, session.provider, settings, providerVersion, true)
      queryClient.setQueryData(usageKey, fresh)
    } catch (err) {
      toast.error(err instanceof Error ? err.message : String(err))
    } finally {
      setForcing(false)
    }
  }

  const [nowSec, setNowSec] = useState(() => Math.floor(Date.now() / 1_000))
  useEffect(() => {
    if (!open) return
    const timer = window.setInterval(() => setNowSec(Math.floor(Date.now() / 1_000)), 30_000)
    return () => window.clearInterval(timer)
  }, [open])
  const tokens = session.context_usage?.tokens ?? 0
  const windowSize = session.context_usage?.window ?? 0
  const pct = windowSize > 0 ? Math.min(100, Math.round((tokens / windowSize) * 100)) : 0
  const radius = 5
  const circumference = 2 * Math.PI * radius
  const dashOffset = circumference * (1 - pct / 100)
  const ringStroke = pct >= 95 ? '#dc2626' : pct >= 80 ? '#d97706' : 'currentColor'

  return (
    <FloatingPopover
      open={open}
      onOpenChange={onOpenChange}
      side="top"
      align="end"
      xstyle={styles.usagePopover}
      trigger={
        <MenuChip active={open} aria-label={t('usage.context_window')}>
          <svg width="14" height="14" viewBox="0 0 14 14" aria-hidden="true">
            <circle
              cx="7"
              cy="7"
              r={radius}
              fill="none"
              stroke="currentColor"
              strokeOpacity="0.22"
              strokeWidth="2.2"
            />
            <circle
              cx="7"
              cy="7"
              r={radius}
              fill="none"
              stroke={ringStroke}
              strokeWidth="2.2"
              strokeDasharray={circumference}
              strokeDashoffset={dashOffset}
              strokeLinecap="round"
              transform="rotate(-90 7 7)"
            />
          </svg>
          {windowSize > 0 ? <span style={{ fontVariantNumeric: 'tabular-nums' }}>{pct}%</span> : null}
        </MenuChip>
      }
    >
      <div {...stylex.props(styles.usageRow)}>
        <div {...stylex.props(styles.usageTitle)}>
          <span>{t('usage.context_window')}</span>
          <span style={{ fontVariantNumeric: 'tabular-nums' }}>
            {windowSize > 0
              ? `${Math.round(tokens / 1_000)}k / ${Math.round(windowSize / 1_000)}k`
              : `${tokens.toLocaleString()} tokens`}
          </span>
        </div>
        <div {...stylex.props(styles.meterTrack)}>
          <div {...stylex.props(styles.meterFill)} style={{ width: `${pct}%` }} />
        </div>
      </div>

      {planQuery.isPending ? (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
          <Skeleton height={12} width="60%" />
          <Skeleton height={4} width="100%" />
        </div>
      ) : planQuery.isError ? (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
          <div {...stylex.props(styles.usageTitle)}>
            <span>{t('usage.plan_limits')}</span>
            <IconButton
              icon="rotateCw"
              size="xs"
              spin={forcing}
              aria-label={t('actions.refresh')}
              onClick={() => void forceRefreshPlan()}
            />
          </div>
          <span style={{ fontSize: 11, opacity: 0.75 }}>
            {t('usage.unavailable', {
              error:
                planQuery.error instanceof Error
                  ? planQuery.error.message
                  : String(planQuery.error),
            })}
          </span>
        </div>
      ) : planQuery.data ? (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
          <div {...stylex.props(styles.usageTitle)}>
            <span>
              {planQuery.data.planLabel
                ? t('usage.plan_limits_named', { plan: planQuery.data.planLabel })
                : t('usage.plan_limits')}
            </span>
            <IconButton
              icon="rotateCw"
              size="xs"
              spin={forcing || planQuery.isFetching}
              aria-label={t('actions.refresh')}
              onClick={() => void forceRefreshPlan()}
            />
          </div>
          {planQuery.data.windows.map((w, idx) => {
            const used = Math.min(100, Math.max(0, Math.round(w.percent)))
            const label = displayPlanWindowLabel(w, t)
            const reset =
              w.resetsAt && w.resetsAt > nowSec
                ? formatResetLabel(w.resetsAt, nowSec, t, eastAsian)
                : null
            return (
              <div key={idx} {...stylex.props(styles.usageRow)}>
                <div {...stylex.props(styles.usageRowHead)}>
                  <span>{label}</span>
                  <span style={{ fontVariantNumeric: 'tabular-nums' }}>
                    {used}%{reset ? ` · ${reset}` : ''}
                  </span>
                </div>
                <div {...stylex.props(styles.meterTrack)}>
                  <div {...stylex.props(styles.meterFill)} style={{ width: `${used}%` }} />
                </div>
              </div>
            )
          })}
          {(planQuery.data.balances ?? []).map((balance, idx) => (
            <div key={idx} {...stylex.props(styles.usageRowHead)}>
              <span>{displayPlanBalanceLabel(balance, t)}</span>
              <span>{formatPlanBalanceValue(balance, t)}</span>
            </div>
          ))}
          {(planQuery.data.bankedResets ?? []).map((reset, idx) => (
            <div key={`banked-${idx}`} {...stylex.props(styles.usageRowHead)}>
              <span>{t('quota.banked', { provider: reset.source, count: reset.count })}</span>
              {reset.usableNow !== null && reset.usableNow !== undefined ? (
                <span>{t('quota.usable_now', { count: reset.usableNow })}</span>
              ) : null}
            </div>
          ))}
        </div>
      ) : null}
    </FloatingPopover>
  )
}
