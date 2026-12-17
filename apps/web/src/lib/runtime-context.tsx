import { useQueryClient } from '@tanstack/react-query'
import {
  mergeLivePlanUsage,
  restoredChallenges,
  type AgentSession,
  type DaemonSettings,
  type GoalOperation,
  type MessageAttachment,
  type PlanUsage,
  type Project,
  type ProviderKind,
  type ProviderProbe,
  type SequencedEvent,
  type UserInputAnswer,
} from '@launcher/client'
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from 'react'
import { toast } from '@ui-sdk/react/toast'
import { useDaemon } from './daemon-context'
import { translate, useI18n } from './i18n'
import { isProjectlessProject } from './project-presentation'
import { MissingRollbackNotice } from './composer-drafts'
import {
  attachSession as attachDaemonSession,
  beginTurn,
  captureTurnCheckpoint,
  captureTurnStart,
  daemonKeys,
  hydrateSession,
  loadDaemonSettings,
  loadTaskState,
  materializeWorktree,
  persistSession,
  probeProvider,
  sessionCwd,
  type TaskState,
} from './daemon-api'
import {
  browserProviderProbeStorage,
  PROVIDER_PROBE_CACHE_STALE_TIME,
  writeProviderProbeCache,
} from './provider-probe-cache'
import {
  reduceRuntimeEvent,
  reduceRuntimeEventBatch,
  type PendingPermission,
  type PendingUserInput,
} from './event-reducer'

/** Coalesce streaming text/reasoning/activity deltas at ~8.3 Hz (120 ms),
 * matching the native desktop app's STREAM_FRAME_INTERVAL cadence. */
const STREAM_FRAME_INTERVAL_MS = 120

const BATCHABLE_EVENT_KINDS = new Set<string>([
  'textDelta',
  'reasoningDelta',
  'activity',
  'richActivity',
  'usageUpdated',
])

function summaryChanged(previous: AgentSession, next: AgentSession): boolean {
  return (
    previous.status !== next.status
    || previous.title !== next.title
    || previous.auto_title !== next.auto_title
    || previous.project_id !== next.project_id
    || previous.provider !== next.provider
    || previous.turns.length !== next.turns.length
    || (previous.messages.length === 0) !== (next.messages.length === 0)
    || previous.last_reply_at !== next.last_reply_at
    || previous.thread_goal?.status !== next.thread_goal?.status
  )
}

interface RuntimeSummary {
  runtimeId: string
  supportsSteer: boolean
  starting: boolean
}

interface RuntimeEntry extends RuntimeSummary {
  permission?: PendingPermission
  userInput?: PendingUserInput
  lastDriverError: string | null
  unsubscribe: () => void
}

export type BackgroundWorkKind = 'process' | 'monitor' | 'subagent'
export type BackgroundWorkStatus =
  | 'starting'
  | 'running'
  | 'monitoring'
  | 'stopping'
  | 'completed'
  | 'failed'
  | 'stopped'
  | 'lost'

export interface BackgroundWorkKey {
  kind: BackgroundWorkKind
  providerId: string
}

export interface BackgroundWorkItem {
  key: BackgroundWorkKey
  title: string
  detail: string | null
  command: string | null
  cwd: string | null
  output: string | null
  outputTruncated: boolean
  startedAtMs: number
  updatedAtMs: number
  durationMs: number | null
  exitCode: number | null
  background: boolean
  canStop: boolean
  controlId: string | null
  originActivityId: string | null
  role: string | null
  model: string | null
  parentId: string | null
  status: BackgroundWorkStatus
}

type BackgroundWorkEvent =
  | { type: 'upsert'; item: BackgroundWorkItem }
  | { type: 'outputDelta'; key: BackgroundWorkKey; delta: string }
  | { type: 'reconcileProcesses'; items: BackgroundWorkItem[] }
  | { type: 'reconcileLive'; items: BackgroundWorkItem[] }
  | { type: 'stopRequested'; key: BackgroundWorkKey }
  | { type: 'stopFailed'; key: BackgroundWorkKey; message: string }

interface RuntimeContextValue {
  restartingProviders: ReadonlySet<ProviderKind>
  restartProvider: (provider: ProviderKind) => Promise<void>
  runtimes: Record<string, RuntimeSummary>
  permissions: Record<string, PendingPermission | undefined>
  userInputs: Record<string, PendingUserInput | undefined>
  backgroundWork: Record<string, BackgroundWorkItem[]>
  responseForks: Record<string, number | undefined>
  messageRewinds: Record<string, number | undefined>
  attachSession: (session: AgentSession) => Promise<boolean>
  sendPrompt: (
    session: AgentSession,
    prompt: string,
    attachments?: MessageAttachment[],
    providerPromptOverride?: string,
    queuedMessageId?: string,
    rollbackNoticeCwd?: string,
  ) => Promise<void>
  steerPrompt: (
    session: AgentSession,
    prompt: string,
    attachments?: MessageAttachment[],
    providerPromptOverride?: string,
  ) => Promise<void>
  sendGoalOperation: (session: AgentSession, operation: GoalOperation) => Promise<void>
  cancel: (sessionId: string) => Promise<void>
  closeSession: (sessionId: string) => Promise<void>
  removeQueuedMessage: (sessionId: string, messageId: string) => Promise<void>
  respond: (sessionId: string, requestId: string, optionId: string) => Promise<void>
  respondUserInput: (
    sessionId: string,
    requestId: string,
    answers: UserInputAnswer[],
  ) => Promise<void>
  refreshBackgroundWork: (sessionId: string) => Promise<void>
  stopBackgroundWork: (sessionId: string, item: BackgroundWorkItem) => Promise<void>
  forkSessionFromResponse: (
    session: AgentSession,
    turnCount: number,
  ) => Promise<{ session: AgentSession; checkpointWarning: string | null }>
  rewindSessionToMessage: (
    session: AgentSession,
    turnCount: number,
    prompt: string,
    attachments?: MessageAttachment[],
  ) => Promise<{ session: AgentSession; cleanupWarning: string | null }>
  saveSession: (session: AgentSession, project?: Project) => Promise<AgentSession>
}

const RuntimeContext = createContext<RuntimeContextValue | null>(null)

export function RuntimeProvider({ children }: { children: ReactNode }) {
  const { client, config, phase, connectionCount } = useDaemon()
  const { locale } = useI18n()
  const localeRef = useRef(locale)
  localeRef.current = locale
  const queryClient = useQueryClient()
  const entries = useRef(new Map<string, RuntimeEntry>())
  const attachRequests = useRef(new Map<string, Promise<boolean>>())
  const persistenceTails = useRef(new Map<string, Promise<AgentSession>>())
  const checkpointCaptures = useRef(new Map<string, Promise<AgentSession>>())
  const projectionPersistTimers = useRef(new Map<string, number>())
  const saveGenerations = useRef(new Map<string, number>())
  const sendPromptRef = useRef<RuntimeContextValue['sendPrompt'] | null>(null)
  const steerPromptRef = useRef<RuntimeContextValue['steerPrompt'] | null>(null)
  const lastEpochRef = useRef<string | null>(null)
  const pendingSteers = useRef(
    new Map<
      string,
      Array<{
        providerPrompt: string
        displayContent: string
        attachments: MessageAttachment[]
      }>
    >(),
  )
  const responseForksInFlight = useRef(new Map<string, number>())
  const messageRewindsInFlight = useRef(new Map<string, number>())
  const restartRequests = useRef(new Set<ProviderKind>())
  const [restartingProviders, setRestartingProviders] = useState<ReadonlySet<ProviderKind>>(new Set())
  const [runtimes, setRuntimes] = useState<Record<string, RuntimeSummary>>({})
  const [permissions, setPermissions] = useState<
    Record<string, PendingPermission | undefined>
  >({})
  const [userInputs, setUserInputs] = useState<
    Record<string, PendingUserInput | undefined>
  >({})
  const [backgroundWork, setBackgroundWork] = useState<Record<string, BackgroundWorkItem[]>>({})
  const [responseForks, setResponseForks] = useState<Record<string, number | undefined>>({})
  const [messageRewinds, setMessageRewinds] = useState<Record<string, number | undefined>>({})

  const cacheSession = useCallback(
    (session: AgentSession, project?: Project, streamingOnly = false) => {
      if (!config) return
      const previous = queryClient.getQueryData<AgentSession>(
        daemonKeys.session(config.address, session.id),
      )
      queryClient.setQueryData(
        daemonKeys.session(config.address, session.id),
        session,
      )
      // During high-frequency streaming deltas, avoid rewriting the global
      // taskState array unless a sidebar-visible summary field actually changed.
      if (streamingOnly && !project && previous && !summaryChanged(previous, session)) {
        return
      }
      queryClient.setQueryData<TaskState>(
        daemonKeys.taskState(config.address),
        (current) => {
          if (!current) return current
          const projects = project
            ? current.projects.some((item) => item.id === project.id)
              ? current.projects.map((item) => (item.id === project.id ? project : item))
              : [...current.projects, project]
            : current.projects
          const sessions = current.sessions.some((item) => item.id === session.id)
            ? current.sessions.map((item) =>
                item.id === session.id ? mergeSessionSummary(item, session) : item,
              )
            : [...current.sessions, session]
          return { ...current, projects, sessions }
        },
      )
    },
    [config, queryClient],
  )

  const persistOrdered = useCallback(
    (session: AgentSession, project?: Project) => {
      if (!client) {
        return Promise.reject(new Error(translate(localeRef.current, 'errors.daemon_disconnected')))
      }
      const previous = persistenceTails.current.get(session.id)
      const operation = (previous ?? Promise.resolve(session))
        .catch(() => session)
        .then(() => persistSession(client, session, project))
      persistenceTails.current.set(session.id, operation)
      void operation
        .finally(() => {
          if (persistenceTails.current.get(session.id) === operation) {
            persistenceTails.current.delete(session.id)
          }
        })
        .catch(() => {})
      return operation
    },
    [client],
  )

  const scheduleProjectionPersist = useCallback(
    (sessionId: string) => {
      if (!config) return
      const pending = projectionPersistTimers.current.get(sessionId)
      if (pending !== undefined) window.clearTimeout(pending)
      const timer = window.setTimeout(() => {
        projectionPersistTimers.current.delete(sessionId)
        const latest = queryClient.getQueryData<AgentSession>(
          daemonKeys.session(config.address, sessionId),
        )
        if (latest) {
          void persistOrdered(latest).catch((error) => toast.error(errorMessage(error)))
        }
      }, 500)
      projectionPersistTimers.current.set(sessionId, timer)
    },
    [config, persistOrdered, queryClient],
  )

  const removeRuntime = useCallback((sessionId: string) => {
    const entry = entries.current.get(sessionId)
    entry?.unsubscribe()
    entries.current.delete(sessionId)
    setPermissions((current) => removeRecordKey(current, sessionId))
    setUserInputs((current) => removeRecordKey(current, sessionId))
    setRuntimes((current) => {
      const next = { ...current }
      delete next[sessionId]
      return next
    })
    setBackgroundWork((current) => current[sessionId]
      ? { ...current, [sessionId]: markBackgroundWorkLost(current[sessionId]) }
      : current)
  }, [])

  const saveSession = useCallback(
    async (session: AgentSession, project?: Project) => {
      if (!client || phase !== 'connected') {
        throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      }
      const previous = config
        ? queryClient.getQueryData<AgentSession>(
            daemonKeys.session(config.address, session.id),
          )
        : undefined
      const generation = (saveGenerations.current.get(session.id) ?? 0) + 1
      saveGenerations.current.set(session.id, generation)
      if (previous) cacheSession(session, project)
      try {
        const runtime = entries.current.get(session.id)
        const requiresRuntimeReset = Boolean(
          runtime
            && previous
            && (
              previous.provider !== session.provider
                || previous.agent_preset !== session.agent_preset
            ),
        )
        if (runtime && requiresRuntimeReset) {
          await client.request({ type: 'closeSession' }, session.id, runtime.runtimeId)
          removeRuntime(session.id)
        } else if (runtime) {
          const response = await client.request(
            {
              type: 'applyOptions',
              options: {
                mode: session.runtime_mode,
                model: session.model ?? null,
                reasoningEffort: session.reasoning_effort ?? null,
                serviceTier: session.service_tier ?? null,
                contextWindow: session.context_window ?? null,
              },
            },
            session.id,
            runtime.runtimeId,
          )
          if (response.type !== 'optionsApplied' || !response.applied) {
            await client.request({ type: 'closeSession' }, session.id, runtime.runtimeId)
            removeRuntime(session.id)
          }
        }
        const saved = await persistOrdered(session, project)
        if (saveGenerations.current.get(session.id) === generation) {
          cacheSession(saved, project)
          saveGenerations.current.delete(session.id)
        }
        return saved
      } catch (error) {
        if (saveGenerations.current.get(session.id) === generation) {
          if (previous) cacheSession(previous)
          saveGenerations.current.delete(session.id)
        }
        throw error
      }
    },
    [client, config, phase, queryClient, cacheSession, persistOrdered, removeRuntime],
  )

  const finalizeSettledTurn = useCallback(
    async (settled: AgentSession): Promise<AgentSession> => {
      if (!client || !config) {
        throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      }

      let saved = await persistOrdered(settled)
      cacheSession(saved)
      const turn = [...saved.turns]
        .reverse()
        .find((candidate) => candidate.status !== 'running' && !candidate.checkpoint)
      if (!turn) return saved

      const taskState = queryClient.getQueryData<TaskState>(
        daemonKeys.taskState(config.address),
      ) ?? await loadTaskState(client)
      const project = taskState.projects.find((candidate) => candidate.id === saved.project_id)
      if (!project) return saved

      let checkpoint: NonNullable<AgentSession['turns'][number]['checkpoint']>
      try {
        checkpoint = await captureTurnCheckpoint(
          client,
          sessionCwd(saved, project),
          saved.id,
          turn.turn_count,
        )
      } catch (error) {
        toast.error(translate(localeRef.current, 'errors.capture_turn_checkpoint', {
          error: errorMessage(error),
        }))
        checkpoint = {
          turn_count: turn.turn_count,
          git_ref: `refs/launcher/session-${saved.id}-turn-${turn.turn_count}`,
          status: 'error',
          files: [],
          additions: 0,
          deletions: 0,
          created_at: Math.floor(Date.now() / 1_000),
        }
      }

      const latest = queryClient.getQueryData<AgentSession>(
        daemonKeys.session(config.address, saved.id),
      ) ?? saved
      if (!latest.turns.some((candidate) => candidate.turn_count === turn.turn_count)) {
        return latest
      }
      saved = {
        ...latest,
        turns: latest.turns.map((candidate) => candidate.turn_count === turn.turn_count
          ? { ...candidate, checkpoint }
          : candidate),
      }
      cacheSession(saved)
      return persistOrdered(saved)
    },
    [client, config, queryClient, cacheSession, persistOrdered],
  )

  const finishSettledTurn = useCallback(
    (settled: AgentSession) => {
      if (checkpointCaptures.current.has(settled.id)) return
      const operation = finalizeSettledTurn(settled)
      checkpointCaptures.current.set(settled.id, operation)
      void operation
        .then(async (saved) => {
          if (checkpointCaptures.current.get(saved.id) !== operation) return
          // Release the checkpoint gate before starting the queued turn. The
          // next send must become a real turn instead of queueing itself again.
          checkpointCaptures.current.delete(saved.id)
          if (!config || saved.status !== 'idle') return
          const latest = queryClient.getQueryData<AgentSession>(
            daemonKeys.session(config.address, saved.id),
          ) ?? saved
          const nextQueued = latest.queued_messages?.[0]
          if (!nextQueued) return
          // Persist the queue removal and the submitted message together.
          await sendPromptRef.current?.(
            latest,
            nextQueued.display_content ?? nextQueued.content,
            nextQueued.attachments ?? [],
            nextQueued.content,
            nextQueued.id,
          )
        })
        .catch((error) => toast.error(errorMessage(error)))
        .finally(() => {
          if (checkpointCaptures.current.get(settled.id) === operation) {
            checkpointCaptures.current.delete(settled.id)
          }
        })
    },
    [config, queryClient, finalizeSettledTurn],
  )

  const subscribe = useCallback(
    function subscribe(session: AgentSession, runtimeId: string, pendingChallenges?: SequencedEvent[], supportsSteer?: boolean): RuntimeEntry {
      if (!client || !config) {
        throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      }
      const entry: RuntimeEntry = {
        runtimeId,
        supportsSteer: supportsSteer ?? false,
        starting: supportsSteer === undefined,
        lastDriverError: null,
        unsubscribe: () => {},
      }
      entries.current.set(session.id, entry)
      setRuntimes((current) => ({ ...current, [session.id]: publicRuntime(entry) }))
      // Keep the live requests in sync before React commits. A reply can race
      // the next prompt, and restoring the same question must preserve its form.
      const applyChallenges = (permission?: PendingPermission | null, userInput?: PendingUserInput | null) => {
        if (permission !== undefined && entry.permission?.requestId !== permission?.requestId) {
          entry.permission = permission ?? undefined
          setPermissions((values) => ({ ...values, [session.id]: permission ?? undefined }))
        }
        if (userInput !== undefined && entry.userInput?.requestId !== userInput?.requestId) {
          entry.userInput = userInput ?? undefined
          setUserInputs((values) => ({ ...values, [session.id]: userInput ?? undefined }))
        }
      }
      const restore = (snapshot: AgentSession, pending: readonly SequencedEvent[]) => {
        if (entries.current.get(session.id) !== entry) return
        const { permission, userInput } = restoredChallenges(snapshot, runtimeId, pending)
        applyChallenges(permission ?? null, userInput ?? null)
      }
      if (pendingChallenges) restore(session, pendingChallenges)
      const pendingDeltaQueue: SequencedEvent[] = []
      let flushTimer: number | null = null

      const flushPendingDeltas = () => {
        if (flushTimer !== null) {
          window.clearTimeout(flushTimer)
          flushTimer = null
        }
        if (pendingDeltaQueue.length === 0) return
        const batch = pendingDeltaQueue.splice(0, pendingDeltaQueue.length)
        const key = daemonKeys.session(config.address, session.id)
        const current = queryClient.getQueryData<AgentSession>(key)
        if (!current) return
        const filtered = batch.filter((item) => !runtimeEventAlreadyApplied(current, item))
        if (filtered.length === 0) return
        const result = reduceRuntimeEventBatch(current, filtered, undefined, entry.lastDriverError)
        cacheSession(result.session, undefined, true)
        scheduleProjectionPersist(session.id)
      }

      const rawUnsubscribe = client.subscribe(session.id, runtimeId, (event) => {
        if (entries.current.get(session.id) !== entry) return
        if (BATCHABLE_EVENT_KINDS.has(event.event.kind)) {
          pendingDeltaQueue.push(event)
          if (flushTimer === null) {
            flushTimer = window.setTimeout(flushPendingDeltas, STREAM_FRAME_INTERVAL_MS)
          }
          return
        }

        flushPendingDeltas()

        const key = daemonKeys.session(config.address, session.id)
        let current = queryClient.getQueryData<AgentSession>(key)
        if (!current || runtimeEventAlreadyApplied(current, event)) return
        if (event.event.kind === 'connected' || event.event.kind === 'turnStarted' || event.event.kind === 'turnFinished') {
          entry.lastDriverError = null
        } else if (event.event.kind === 'error' && typeof event.event.payload === 'string') {
          entry.lastDriverError = event.event.payload
        } else if (event.event.kind === 'planUsageUpdated') {
          const incoming = event.event.payload as PlanUsage
          queryClient.setQueryData<PlanUsage | null>(
            daemonKeys.planUsage(config.address, current.provider),
            (previous) => mergeLivePlanUsage(previous, incoming),
          )
        }
        if (event.event.kind === 'backgroundWork') {
          const backgroundEvent = decodeBackgroundWorkEvent(event.event.payload)
          if (backgroundEvent) {
            setBackgroundWork((current) => ({
              ...current,
              [session.id]: reduceBackgroundWork(current[session.id] ?? [], backgroundEvent),
            }))
          }
        }
        if (event.event.kind === 'steerAccepted') {
          const payload = event.event.payload as { message?: string }
          const pending = pendingSteers.current.get(session.id)?.shift()
          const steerText = payload?.message ?? pending?.providerPrompt
          if (pending || (typeof steerText === 'string' && steerText.trim())) {
            const turnId = current.turns.at(-1)?.id ?? null
            current = {
              ...current,
              messages: [
                ...current.messages,
                {
                  id: crypto.randomUUID(),
                  turn_id: turnId,
                  role: 'user',
                  content: steerText ?? '',
                  display_content:
                    pending &&
                    (pending.attachments.length || pending.providerPrompt !== pending.displayContent)
                      ? pending.displayContent
                      : null,
                  attachments: pending?.attachments ?? [],
                  created_at: Math.floor(Date.now() / 1_000),
                  streaming: false,
                },
              ],
            }
          }
        } else if (event.event.kind === 'steerRejected') {
          const payload = event.event.payload as { reason?: string } | null
          const pending = pendingSteers.current.get(session.id)?.shift()
          if (pending) {
            const existingQueue = current.queued_messages ?? []
            const prepended: AgentSession = {
              ...current,
              queued_messages: [
                {
                  id: crypto.randomUUID(),
                  content: pending.providerPrompt,
                  display_content:
                    pending.attachments.length || pending.providerPrompt !== pending.displayContent
                      ? pending.displayContent
                      : null,
                  attachments: pending.attachments,
                  created_at: Math.floor(Date.now() / 1_000),
                },
                ...existingQueue,
              ],
            }
            current = prepended
            cacheSession(current)
            void persistOrdered(current).catch((error) => toast.error(errorMessage(error)))
            toast.error(
              payload?.reason?.trim() || translate(localeRef.current, 'session.steer_rejected_plain'),
            )
            // If the turn already settled cleanly while the steer was in flight,
            // drain the queued message immediately instead of stranding it.
            const hasRunningTurn = current.turns.at(-1)?.status === 'running'
            if (!hasRunningTurn && current.status === 'idle') {
              const [nextQueued, ...restQueue] = current.queued_messages ?? []
              if (nextQueued) {
                const drained = { ...current, queued_messages: restQueue }
                cacheSession(drained)
                void persistOrdered(drained)
                  .then(() =>
                    sendPromptRef.current?.(
                      drained,
                      nextQueued.display_content ?? nextQueued.content,
                      nextQueued.attachments ?? [],
                      nextQueued.content,
                    ),
                  )
                  .catch((error) => toast.error(errorMessage(error)))
              }
            }
          }
        }
        const result = reduceRuntimeEvent(current, event, undefined, entry.lastDriverError)
        cacheSession(result.session)
        scheduleProjectionPersist(session.id)
        applyChallenges(result.permission, result.userInput)
        if (result.error) toast.error(result.error)
        if (result.settled) {
          const projectionTimer = projectionPersistTimers.current.get(session.id)
          if (projectionTimer !== undefined) {
            window.clearTimeout(projectionTimer)
            projectionPersistTimers.current.delete(session.id)
          }
          const activeRuntime = entries.current.get(session.id)
          if (activeRuntime && client.connected) {
            void client
              .notify({ type: 'refreshBackgroundWork' }, session.id, activeRuntime.runtimeId)
              .catch(() => {})
          }
          if (
            typeof document !== 'undefined' &&
            document.hidden &&
            typeof Notification !== 'undefined' &&
            Notification.permission === 'granted'
          ) {
            try {
              const title = result.session.auto_title || result.session.title || 'Launcher'
              new Notification(title, {
                body:
                  result.session.status === 'failed'
                    ? translate(localeRef.current, 'session.stopped')
                    : translate(localeRef.current, 'session.turn_completed'),
              })
            } catch {
              // ignore notification failures
            }
          }
          void Promise.all([
            queryClient.invalidateQueries({
              queryKey: ['daemon', config.address, 'workspace'],
            }),
            queryClient.invalidateQueries({
              queryKey: ['daemon', config.address, 'workspace-repositories'],
            }),
            queryClient.invalidateQueries({
              queryKey: ['daemon', config.address, 'workspace-tree'],
            }),
            queryClient.invalidateQueries({
              queryKey: ['daemon', config.address, 'workspace-file'],
            }),
            queryClient.invalidateQueries({
              queryKey: ['daemon', config.address, 'workspace-diff'],
            }),
            queryClient.invalidateQueries({
              queryKey: daemonKeys.sessionTurnRefsRoot(config.address),
            }),
            queryClient.invalidateQueries({
              queryKey: daemonKeys.composerSources(config.address),
            }),
          ])
          finishSettledTurn(result.session)
        }
        if (result.removeRuntime) removeRuntime(session.id)
      }, (snapshot, attached) => {
        if (entries.current.get(session.id) !== entry) return
        if (attached.runtimeId !== runtimeId) {
          removeRuntime(session.id)
          if (attached.runtimeId) {
            subscribe(snapshot, attached.runtimeId, attached.pendingChallenges, attached.supportsSteer)
          }
        } else if (attached.pendingChallenges || snapshot.turns.at(-1)?.status !== 'running') {
          restore(snapshot, attached.pendingChallenges ?? [])
        }
      })
      const unsubscribe = () => {
        if (flushTimer !== null) {
          window.clearTimeout(flushTimer)
          flushTimer = null
        }
        pendingDeltaQueue.length = 0
        rawUnsubscribe()
      }
      if (entries.current.get(session.id) === entry) {
        entry.unsubscribe = unsubscribe
      } else {
        unsubscribe()
      }
      return entry
    },
    [
      client,
      config,
      queryClient,
      cacheSession,
      removeRuntime,
      persistOrdered,
      scheduleProjectionPersist,
      finishSettledTurn,
    ],
  )

  const attachSession = useCallback<RuntimeContextValue['attachSession']>(
    (session) => {
      if (!client || !config || phase !== 'connected') return Promise.resolve(false)
      if (entries.current.has(session.id)) return Promise.resolve(true)
      const pending = attachRequests.current.get(session.id)
      if (pending) return pending

      const request = (async () => {
        // The task list also attaches background sessions. Its skeletons have
        // no turn or cursor, so share any in-flight hydration before replay.
        const key = daemonKeys.session(config.address, session.id)
        const cached = queryClient.getQueryData<AgentSession>(key)
        if ((cached ?? session).detail_loaded === false) {
          const loaded = await queryClient.fetchQuery({
            queryKey: key,
            queryFn: () => hydrateSession(client, session.id),
          })
          if (!loaded || !client.connected) return false
          if (entries.current.has(session.id)) return true
        }
        const attached = await attachDaemonSession(client, session.id)
        if (!client.connected) return false
        if (!attached || entries.current.has(session.id)) {
          return entries.current.has(session.id)
        }
        const current = queryClient.getQueryData<AgentSession>(key) ?? session
        const runtime = subscribe(current, attached.runtimeId, attached.pendingChallenges, attached.supportsSteer)
        if (entries.current.get(session.id) !== runtime) return false
        void client
          .notify({ type: 'refreshBackgroundWork' }, session.id, runtime.runtimeId)
          .catch(() => {})
        return true
      })().finally(() => {
        if (attachRequests.current.get(session.id) === request) {
          attachRequests.current.delete(session.id)
        }
      })
      attachRequests.current.set(session.id, request)
      return request
    },
    [client, config, phase, queryClient, subscribe],
  )

  // Start replaces the session's previous daemon process. Subscribe first
  // so the new runtime's initial events cannot race its response.
  const startRuntime = useCallback(
    async (session: AgentSession, project: Project, binary: string) => {
      if (!client) throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      const runtimeId = crypto.randomUUID()
      const runtime = subscribe(session, runtimeId)
      const response = await client.request(
        {
          type: 'start',
          options: {
            provider: session.provider,
            binary,
            cwd: sessionCwd(session, project),
            mode: session.runtime_mode,
            model: session.model ?? null,
            reasoningEffort: session.reasoning_effort ?? null,
            serviceTier: session.service_tier ?? null,
            contextWindow: session.context_window ?? null,
            agentPreset: session.agent_preset ?? null,
            computerUseEnabled: false,
            providerCursor: session.provider_cursor as never,
          },
        },
        session.id,
        runtimeId,
      )
      if (response.type !== 'started') {
        throw new Error(translate(localeRef.current, 'errors.unexpected_daemon_response', {
          expected: 'started', actual: response.type,
        }))
      }
      if (entries.current.get(session.id) !== runtime) {
        throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      }
      runtime.supportsSteer = response.supportsSteer
      runtime.starting = false
      setRuntimes((current) => ({ ...current, [session.id]: publicRuntime(runtime) }))
      return runtime
    },
    [client, subscribe],
  )

  const liveWork = useRef(backgroundWork)
  liveWork.current = backgroundWork
  const restartProvider = useCallback<RuntimeContextValue['restartProvider']>(
    async (provider) => {
      if (!client || !config || restartRequests.current.has(provider)) return
      const name = providerName(provider)
      const language = localeRef.current
      restartRequests.current.add(provider)
      setRestartingProviders(new Set(restartRequests.current))
      try {
        const settings = await loadDaemonSettings(client)
        const override = settings.provider_binary_overrides?.[provider] ?? null
        const [probe, state] = await Promise.all([
          probeProvider(client, provider, settings),
          loadTaskState(client),
        ])
        const binary = probe.path
        if (!binary) throw new Error(translate(language, 'errors.provider_not_installed', { provider: name }))
        if (!client.connected) throw new Error(translate(language, 'errors.daemon_disconnected'))
        queryClient.setQueryData(daemonKeys.provider(config.address, provider, override), probe)
        writeProviderProbeCache(browserProviderProbeStorage(), config.address, provider, override, probe)
        // List rows omit the workspace and provider cursor. Recover any
        // evicted session detail before taking the final busy-state snapshot.
        const sessions = state.sessions.filter((session) => session.provider === provider)
        await Promise.all(sessions.filter((session) => entries.current.has(session.id)).map(async ({ id }) => {
          const key = daemonKeys.session(config.address, id)
          const cached = queryClient.getQueryData<AgentSession>(key)
          if (cached && cached.detail_loaded !== false) return
          const detail = await hydrateSession(client, id)
          const latest = queryClient.getQueryData<AgentSession>(key)
          if (detail && (!latest || latest.detail_loaded === false)) queryClient.setQueryData(key, detail)
        }))
        const targets = []
        for (const summary of sessions) {
          const session = queryClient.getQueryData<AgentSession>(
            daemonKeys.session(config.address, summary.id),
          ) ?? summary
          const entry = entries.current.get(session.id)
          if (
            session.provider !== provider || entry?.starting ||
            !['idle', 'failed'].includes(summary.status) ||
            !['idle', 'failed'].includes(session.status) ||
            session.turns.at(-1)?.status === 'running' ||
            attachRequests.current.has(session.id) || saveGenerations.current.has(session.id) ||
            responseForksInFlight.current.has(session.id) || messageRewindsInFlight.current.has(session.id) ||
            liveWork.current[session.id]?.some((item) => isLiveBackgroundStatus(item.status))
          ) {
            toast.error(translate(language, 'models.restart_busy', { provider: name }))
            return
          }
          if (!entry) continue
          if (session.detail_loaded === false) throw new Error(translate(language, 'models.restart_changed'))
          const project = state.projects.find((item) => item.id === session.project_id)
          if (!project) throw new Error(translate(language, 'errors.task_project_not_found'))
          targets.push({ session, project, entry })
        }
        const results = await Promise.allSettled(targets.map(async ({ session, project, entry }) => {
          entry.unsubscribe()
          const started = startRuntime(session, project, binary)
          const replacement = entries.current.get(session.id)
          try {
            await started
          } catch (error) {
            if (entries.current.get(session.id) === replacement) removeRuntime(session.id)
            throw error
          }
        }))
        const failed = results.find((result) => result.status === 'rejected')
        if (failed) throw failed.reason
        void queryClient.invalidateQueries({
          queryKey: [...daemonKeys.providers(config.address), 'inspect', provider],
        })
        toast.success(translate(language, targets.length ? 'models.restarted' : 'models.restart_idle', {
          provider: name,
        }))
      } catch (error) {
        toast.error(translate(language, 'models.restart_failed', { provider: name, error: errorMessage(error) }))
      } finally {
        restartRequests.current.delete(provider)
        setRestartingProviders(new Set(restartRequests.current))
      }
    },
    [client, config, queryClient, removeRuntime, startRuntime],
  )

  const sendPrompt = useCallback(
    async (
      inputSession: AgentSession,
      rawPrompt: string,
      attachments: MessageAttachment[] = [],
      providerPromptOverride?: string,
      queuedMessageId?: string,
      rollbackNoticeCwd?: string,
    ) => {
      if (!client || !config || phase !== 'connected') {
        throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      }
      const prompt = rawPrompt.trim()
      if (!prompt && attachments.length === 0) return
      const providerPrompt = providerPromptOverride === undefined
        ? [
            prompt,
            attachments.map((attachment) => `@${attachment.mention}`).join(' '),
          ]
            .filter(Boolean)
            .join(' ')
        : providerPromptOverride.trim()
      const currentSession = queryClient.getQueryData<AgentSession>(
        daemonKeys.session(config.address, inputSession.id),
      ) ?? inputSession
      if (queuedMessageId && (currentSession.status !== 'idle' ||
        currentSession.queued_messages?.[0]?.id !== queuedMessageId ||
        checkpointCaptures.current.has(currentSession.id))) return
      if (currentSession.status === 'background' && steerPromptRef.current) {
        await steerPromptRef.current(currentSession, prompt, attachments, providerPrompt)
        return
      }
      if (
        currentSession.status === 'connecting' ||
        currentSession.status === 'working' ||
        currentSession.status === 'waiting' ||
        checkpointCaptures.current.has(currentSession.id)
      ) {
        const queued = queueSubmission(currentSession, prompt, providerPrompt, attachments)
        cacheSession(queued)
        await persistOrdered(queued)
        return
      }

      if (!entries.current.has(currentSession.id)) {
        await attachSession(currentSession)
      }

      const catalogKey = daemonKeys.taskState(config.address)
      const listed = queryClient.getQueryData<TaskState>(catalogKey)?.sessions
        .some((item) => item.id === currentSession.id)
      let session = beginTurn(currentSession, prompt, attachments, queuedMessageId)
      cacheSession(session)
      // The ids ride along with the prompt so every other client attached to
      // the runtime mirrors this turn and its user message under the same rows.
      const submittedTurn = session.turns.at(-1)
      const submittedMessage = session.messages.find(
        (message) => message.turn_id === submittedTurn?.id && message.role === 'user',
      )

      let project: Project
      let runtime = entries.current.get(currentSession.id)
      let startup: { probe: ProviderProbe; settings: DaemonSettings } | null = null
      try {
        const state = await loadTaskState(client)
        const foundProject = state.projects.find((item) => item.id === currentSession.project_id)
        if (!foundProject) throw new Error(translate(localeRef.current, 'errors.task_project_not_found'))
        project = foundProject

        if (!runtime) {
          const settings = await queryClient.fetchQuery({
            queryKey: daemonKeys.settings(config.address),
            queryFn: () => loadDaemonSettings(client),
            staleTime: 60_000,
          })
          const binaryOverride = settings.provider_binary_overrides?.[currentSession.provider] ?? null
          const providerProbe = await queryClient.fetchQuery({
            queryKey: daemonKeys.provider(config.address, currentSession.provider, binaryOverride),
            queryFn: async () => {
              const data = await probeProvider(client, currentSession.provider, settings)
              writeProviderProbeCache(
                browserProviderProbeStorage(),
                config.address,
                currentSession.provider,
                binaryOverride,
                data,
              )
              return data
            },
            staleTime: PROVIDER_PROBE_CACHE_STALE_TIME,
          })
          if (!providerProbe.installed || !providerProbe.path) {
            throw new Error(translate(localeRef.current, 'errors.provider_not_installed', {
              provider: providerName(currentSession.provider),
            }))
          }
          startup = { probe: providerProbe, settings }
        }

        session = await materializeWorktree(
          client,
          session,
          project,
          prompt || attachments[0]?.name || 'task',
        )
        const turnCount = session.turns.at(-1)?.turn_count
        if (turnCount !== undefined) {
          const cwd = sessionCwd(session, project)
          let available: boolean | undefined
          try {
            available = await captureTurnStart(client, cwd, session.id, turnCount)
          } catch (error) {
            toast.error(translate(localeRef.current, 'errors.capture_pre_turn_checkpoint', {
              error: errorMessage(error),
            }))
          }
          if (
            available === false && !queuedMessageId &&
            currentSession.workspace?.kind !== 'newWorktree' &&
            !isProjectlessProject(project, state.projectlessRoot) &&
            rollbackNoticeCwd !== cwd
          ) {
            // Discovery lost the race or the checkout vanished. Return the
            // unsent draft and let the user make a backup before retrying.
            const key = daemonKeys.workspace(config.address, cwd)
            await queryClient.cancelQueries({ queryKey: key, exact: true })
            queryClient.setQueryData(key, null)
            throw new MissingRollbackNotice(translate(localeRef.current, 'workspace.rollback_retry'))
          }
        }
        session = await persistOrdered(session)
        cacheSession(session)
      } catch (error) {
        if (error instanceof MissingRollbackNotice && listed === false) {
          // Restore the project-scoped composer. Keeping an optimistic row
          // here would leave the editor pointing at a non-existent session.
          // Blank tasks keep their project and model in the editor. A stale
          // cache entry would override changes made before retrying.
          queryClient.removeQueries({
            queryKey: daemonKeys.session(config.address, currentSession.id),
            exact: true,
          })
          queryClient.setQueryData<TaskState>(catalogKey, (state) => state && ({
            ...state,
            sessions: state.sessions.filter((item) => item.id !== currentSession.id),
          }))
        } else {
          cacheSession(currentSession)
        }
        throw error
      }

      try {
        if (!runtime) {
          runtime = await startRuntime(session, project, startup!.probe.path!)
        }
        await client.request(
          {
            type: 'prompt',
            prompt: providerPrompt,
            turnId: submittedTurn?.id ?? null,
            messageId: submittedMessage?.id ?? null,
          },
          session.id,
          runtime.runtimeId,
        )
      } catch (error) {
        if (!client.connected || client.daemonInfo?.capabilities.includes('sessionHeads')) {
          client.reconcileSession(session.id)
          throw error
        }
        removeRuntime(session.id)
        const failed = reduceRuntimeEvent(
          session,
          syntheticEvent(session.id, runtime?.runtimeId ?? '', 'turnFinished', {
            success: false,
            summary: errorMessage(error),
          }),
        ).session
        cacheSession(failed)
        finishSettledTurn(failed)
        throw error
      }
    },
    [
      client,
      config,
      phase,
      queryClient,
      cacheSession,
      attachSession,
      startRuntime,
      removeRuntime,
      persistOrdered,
      finishSettledTurn,
    ],
  )

  /**
   * Read or mutate the session's provider-persisted thread goal. Goals attach
   * to the provider thread, not to any turn — the Codex CLI starts its thread
   * at launch, so `/goal` works there before the first message. When no
   * runtime exists yet this starts one without beginning a turn; the daemon
   * socket serializes the start request ahead of the goal command.
   */
  const sendGoalOperation = useCallback(
    async (inputSession: AgentSession, operation: GoalOperation) => {
      if (!client || !config || phase !== 'connected') {
        throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      }
      const currentSession = queryClient.getQueryData<AgentSession>(
        daemonKeys.session(config.address, inputSession.id),
      ) ?? inputSession
      // Activating a goal on an idle thread makes Codex pursue it right away,
      // so begin its turn optimistically — the way a submission's turn begins
      // at accept — instead of showing the empty-task page until the
      // provider's start report arrives. `turnStarted` confirms it; errors
      // and the watchdog below unwind an unconfirmed one. A submitted
      // objective also leaves a persistent transcript record — the centered
      // pill a system message renders as. Pushed turn-less so it survives an
      // unwound pursuit.
      const activating = operation.kind === 'set' && operation.status === 'active'
      const objective = operation.kind === 'set' ? operation.objective : null
      const idle = !['connecting', 'working', 'waiting', 'background'].includes(currentSession.status)
        && currentSession.turns.at(-1)?.status !== 'running'
      const now = Math.floor(Date.now() / 1_000)
      let restoreOnFailure: AgentSession | null = null
      let optimisticSession: AgentSession | null = null
      if (objective || (activating && idle)) {
        restoreOnFailure = currentSession
        optimisticSession = {
          ...currentSession,
          messages: [...currentSession.messages],
          turns: [...currentSession.turns],
          updated_at: now,
        }
        if (objective) {
          if (
            optimisticSession.title === 'New task'
            && !optimisticSession.auto_title
            && !optimisticSession.messages.some((message) => message.role === 'user')
          ) {
            optimisticSession.auto_title = objective.split(/\s+/u).filter(Boolean).slice(0, 7).join(' ') || null
          }
          optimisticSession.messages.push({
            id: crypto.randomUUID(),
            turn_id: null,
            role: 'system',
            content: translate(localeRef.current, 'goal.set_notice', {
              objective: noticeObjective(objective),
            }),
            created_at: now,
            streaming: false,
          })
        }
        if (activating && idle) {
          const pursuitTurnId = crypto.randomUUID()
          optimisticSession.status = 'connecting'
          optimisticSession.turns.push({
            id: pursuitTurnId,
            turn_count: optimisticSession.turns.length + 1,
            status: 'running',
            provider_turn_started: false,
            provider_resume_at: null,
            started_at: now,
            completed_at: null,
            checkpoint: null,
          })
          window.setTimeout(() => {
            const cached = queryClient.getQueryData<AgentSession>(
              daemonKeys.session(config.address, currentSession.id),
            )
            const pursuit = cached?.turns.at(-1)
            if (
              cached && pursuit && pursuit.id === pursuitTurnId
              && pursuit.status === 'running'
              && !pursuit.provider_turn_started
              && !cached.messages.some((message) => message.turn_id === pursuit.id)
            ) {
              cacheSession({
                ...cached,
                status: 'idle',
                turns: cached.turns.slice(0, -1),
              })
            }
          }, 30_000)
        }
        cacheSession(optimisticSession)
        optimisticSession = await persistOrdered(optimisticSession)
        cacheSession(optimisticSession)
      }
      try {
        if (!entries.current.has(currentSession.id)) {
          await attachSession(currentSession)
        }
        const attached = entries.current.get(currentSession.id)
        if (attached) {
          await client.notify({ type: 'goal', operation }, currentSession.id, attached.runtimeId)
          return
        }
      } catch (error) {
        if (restoreOnFailure) cacheSession(restoreOnFailure)
        throw error
      }

      const state = await loadTaskState(client)
      const project = state.projects.find((item) => item.id === currentSession.project_id)
      if (!project) {
        throw new Error(translate(localeRef.current, 'errors.task_project_not_found'))
      }
      const settings = await queryClient.fetchQuery({
        queryKey: daemonKeys.settings(config.address),
        queryFn: () => loadDaemonSettings(client),
        staleTime: 60_000,
      })
      const binaryOverride = settings.provider_binary_overrides?.[currentSession.provider] ?? null
      const providerProbe = await queryClient.fetchQuery({
        queryKey: daemonKeys.provider(config.address, currentSession.provider, binaryOverride),
        queryFn: async () => {
          const data = await probeProvider(client, currentSession.provider, settings)
          writeProviderProbeCache(
            browserProviderProbeStorage(),
            config.address,
            currentSession.provider,
            binaryOverride,
            data,
          )
          return data
        },
        staleTime: PROVIDER_PROBE_CACHE_STALE_TIME,
      })
      if (!providerProbe.installed || !providerProbe.path) {
        throw new Error(translate(localeRef.current, 'errors.provider_not_installed', {
          provider: providerName(currentSession.provider),
        }))
      }
      // A fresh worktree task names its branch after the first prompt; when
      // the goal arrives first, the objective is that intent.
      const namingPrompt = operation.kind === 'set' && operation.objective
        ? operation.objective
        : 'goal'
      let session = await materializeWorktree(
        client,
        optimisticSession ?? currentSession,
        project,
        namingPrompt,
      )
      session = await persistOrdered(session)
      cacheSession(session)
      try {
        const runtime = await startRuntime(session, project, providerProbe.path)
        await client.notify({ type: 'goal', operation }, session.id, runtime.runtimeId)
      } catch (error) {
        removeRuntime(session.id)
        if (restoreOnFailure) cacheSession(restoreOnFailure)
        throw error
      }
    },
    [
      client,
      config,
      phase,
      queryClient,
      cacheSession,
      attachSession,
      startRuntime,
      removeRuntime,
      persistOrdered,
    ],
  )

  sendPromptRef.current = sendPrompt

  const steerPrompt = useCallback<RuntimeContextValue['steerPrompt']>(
    async (session, rawPrompt, attachments = [], providerPromptOverride) => {
      if (!client || phase !== 'connected') {
        throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      }
      const prompt = rawPrompt.trim()
      if (!prompt && attachments.length === 0) return
      const providerPrompt = providerPromptOverride === undefined
        ? [
            prompt,
            attachments.map((attachment) => `@${attachment.mention}`).join(' '),
          ].filter(Boolean).join(' ')
        : providerPromptOverride.trim()
      const runtime = entries.current.get(session.id)
      if (
        !runtime ||
        !runtime.supportsSteer ||
        session.status === 'connecting' ||
        session.status === 'idle' ||
        session.status === 'failed'
      ) {
        await sendPrompt(session, prompt, attachments, providerPrompt)
        return
      }
      const pending = pendingSteers.current.get(session.id) ?? []
      pending.push({ providerPrompt, displayContent: prompt, attachments })
      pendingSteers.current.set(session.id, pending)
      await client.request({ type: 'steer', prompt: providerPrompt }, session.id, runtime.runtimeId)
    },
    [client, phase, sendPrompt],
  )

  steerPromptRef.current = steerPrompt

  const removeQueuedMessage = useCallback(
    async (sessionId: string, messageId: string) => {
      if (!config) throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      const key = daemonKeys.session(config.address, sessionId)
      const session = queryClient.getQueryData<AgentSession>(key)
      if (!session) throw new Error(translate(localeRef.current, 'errors.task_not_loaded'))
      const next = {
        ...session,
        queued_messages: (session.queued_messages ?? []).filter((message) => message.id !== messageId),
      }
      cacheSession(next)
      await persistOrdered(next)
    },
    [config, queryClient, cacheSession, persistOrdered],
  )

  const cancel = useCallback(
    async (sessionId: string) => {
      if (!client) throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      const runtime = entries.current.get(sessionId)
      if (!runtime) throw new Error(translate(localeRef.current, 'errors.no_live_runtime'))
      await client.request({ type: 'cancel' }, sessionId, runtime.runtimeId)
    },
    [client],
  )

  const closeSession = useCallback(
    async (sessionId: string) => {
      if (!client || phase !== 'connected') {
        throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      }
      const runtime = entries.current.get(sessionId)
      if (runtime) {
        await client.request({ type: 'closeSession' }, sessionId, runtime.runtimeId)
        removeRuntime(sessionId)
      }
      const pendingPersistence = persistenceTails.current.get(sessionId)
      if (pendingPersistence) await pendingPersistence.catch(() => undefined)
      const pendingCheckpoint = checkpointCaptures.current.get(sessionId)
      checkpointCaptures.current.delete(sessionId)
      if (pendingCheckpoint) await pendingCheckpoint.catch(() => undefined)
      persistenceTails.current.delete(sessionId)
      saveGenerations.current.delete(sessionId)
      pendingSteers.current.delete(sessionId)
      setBackgroundWork((current) => removeRecordKey(current, sessionId))
    },
    [client, phase, removeRuntime],
  )

  const markWorking = useCallback((sessionId: string, runtime: RuntimeEntry) => {
    if (!config || runtime.permission || runtime.userInput) return
    const session = queryClient.getQueryData<AgentSession>(daemonKeys.session(config.address, sessionId))
    if (session?.status === 'waiting' && session.turns.at(-1)?.status === 'running'
        && session.runtime_event_cursor?.runtime_id === runtime.runtimeId) {
      cacheSession({ ...session, status: 'working' })
    }
  }, [config, queryClient, cacheSession])

  const respond = useCallback(
    async (sessionId: string, requestId: string, optionId: string) => {
      if (!client) throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      const runtime = entries.current.get(sessionId)
      if (!runtime) throw new Error(translate(localeRef.current, 'errors.no_live_runtime'))
      const permission = runtime.permission
      await client.request(
        { type: 'respond', requestId, optionId },
        sessionId,
        runtime.runtimeId,
      )
      if (entries.current.get(sessionId) !== runtime || permission?.requestId !== requestId || runtime.permission !== permission) return
      runtime.permission = undefined
      setPermissions((current) => removeRecordKey(current, sessionId))
      markWorking(sessionId, runtime)
    },
    [client, markWorking],
  )

  const respondUserInput = useCallback(
    async (sessionId: string, requestId: string, answers: UserInputAnswer[]) => {
      if (!client) throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      const runtime = entries.current.get(sessionId)
      if (!runtime) throw new Error(translate(localeRef.current, 'errors.no_live_runtime'))
      const userInput = runtime.userInput
      await client.request(
        { type: 'respondUserInput', requestId, answers },
        sessionId,
        runtime.runtimeId,
      )
      if (entries.current.get(sessionId) !== runtime || userInput?.requestId !== requestId || runtime.userInput !== userInput) return
      runtime.userInput = undefined
      setUserInputs((current) => removeRecordKey(current, sessionId))
      markWorking(sessionId, runtime)
    },
    [client, markWorking],
  )

  const refreshBackgroundWork = useCallback(
    async (sessionId: string) => {
      if (!client || phase !== 'connected') return
      const runtime = entries.current.get(sessionId)
      if (!runtime) return
      await client.notify(
        { type: 'refreshBackgroundWork' },
        sessionId,
        runtime.runtimeId,
      )
    },
    [client, phase],
  )

  const stopBackgroundWork = useCallback(
    async (sessionId: string, item: BackgroundWorkItem) => {
      if (!client || phase !== 'connected' || !item.controlId) return
      const runtime = entries.current.get(sessionId)
      if (!runtime) {
        setBackgroundWork((current) => ({
          ...current,
          [sessionId]: markBackgroundWorkLost(current[sessionId] ?? []),
        }))
        return
      }
      setBackgroundWork((current) => ({
        ...current,
        [sessionId]: reduceBackgroundWork(current[sessionId] ?? [], {
          type: 'stopRequested',
          key: item.key,
        }),
      }))
      try {
        await client.notify(
          {
            type: 'stopBackgroundWork',
            key: item.key as never,
            controlId: item.controlId,
          },
          sessionId,
          runtime.runtimeId,
        )
      } catch (error) {
        setBackgroundWork((current) => ({
          ...current,
          [sessionId]: reduceBackgroundWork(current[sessionId] ?? [], {
            type: 'stopFailed',
            key: item.key,
            message: errorMessage(error),
          }),
        }))
        throw error
      }
    },
    [client, phase],
  )

  const forkSessionFromResponse = useCallback(
    async (session: AgentSession, turnCount: number) => {
      if (!client || !config || phase !== 'connected') {
        throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      }
      if (responseForksInFlight.current.has(session.id)) {
        throw new Error(translate(localeRef.current, 'errors.task_already_forking'))
      }
      responseForksInFlight.current.set(session.id, turnCount)
      setResponseForks((current) => ({ ...current, [session.id]: turnCount }))
      try {
        const runtime = entries.current.get(session.id)
        const response = await client.request(
          { type: 'forkSessionFromResponse', turnCount, expectedTailId: session.turns.at(-1)?.id },
          session.id,
          runtime?.runtimeId,
        )
        if (response.type !== 'sessionForked') {
          throw new Error(translate(localeRef.current, 'errors.unexpected_daemon_response', {
            expected: 'sessionForked',
            actual: response.type,
          }))
        }
        cacheSession(response.session)
        await queryClient.invalidateQueries({
          queryKey: daemonKeys.taskState(config.address),
        })
        return {
          session: response.session,
          checkpointWarning: response.checkpointWarning,
        }
      } finally {
        responseForksInFlight.current.delete(session.id)
        setResponseForks((current) => removeRecordKey(current, session.id))
      }
    },
    [client, config, phase, queryClient, cacheSession],
  )

  const rewindSessionToMessage = useCallback(
    async (
      session: AgentSession,
      turnCount: number,
      prompt: string,
      attachments: MessageAttachment[] = [],
    ) => {
      if (!client || !config || phase !== 'connected') {
        throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      }
      if (messageRewindsInFlight.current.has(session.id)) {
        throw new Error(translate(localeRef.current, 'errors.task_already_rewinding'))
      }
      messageRewindsInFlight.current.set(session.id, turnCount)
      setMessageRewinds((current) => ({ ...current, [session.id]: turnCount }))
      try {
        const pendingPersistence = persistenceTails.current.get(session.id)
        if (pendingPersistence) await pendingPersistence
        const runtime = entries.current.get(session.id)
        const response = await client.request(
          { type: 'rewindSessionToMessage', turnCount, expectedTailId: session.turns.at(-1)?.id },
          session.id,
          runtime?.runtimeId,
        )
        if (response.type !== 'sessionRewound') {
          throw new Error(translate(localeRef.current, 'errors.unexpected_daemon_response', {
            expected: 'sessionRewound',
            actual: response.type,
          }))
        }

        removeRuntime(session.id)
        cacheSession(response.session)
        void Promise.all([
          queryClient.invalidateQueries({
            queryKey: daemonKeys.sessionTurnRefsRoot(config.address),
          }),
          queryClient.invalidateQueries({
            queryKey: ['daemon', config.address, 'workspace'],
          }),
          queryClient.invalidateQueries({
            queryKey: ['daemon', config.address, 'workspace-repositories'],
          }),
          queryClient.invalidateQueries({
            queryKey: ['daemon', config.address, 'workspace-tree'],
          }),
          queryClient.invalidateQueries({
            queryKey: ['daemon', config.address, 'workspace-diff'],
          }),
        ]).catch(() => {})
        await sendPrompt(response.session, prompt, attachments)
        return {
          session: response.session,
          cleanupWarning: response.cleanupWarning,
        }
      } finally {
        messageRewindsInFlight.current.delete(session.id)
        setMessageRewinds((current) => removeRecordKey(current, session.id))
      }
    },
    [client, config, phase, queryClient, cacheSession, removeRuntime, sendPrompt],
  )

  // Poll daemon background work while any live process/subagent exists.
  const hasLiveBackgroundWork = useMemo(
    () =>
      Object.values(backgroundWork).some((items) =>
        items.some(
          (item) =>
            item.status === 'starting' ||
            item.status === 'running' ||
            item.status === 'monitoring',
        ),
      ),
    [backgroundWork],
  )

  useEffect(() => {
    if (!client || phase !== 'connected' || !hasLiveBackgroundWork) return
    const timer = window.setInterval(() => {
      for (const [sessionId, items] of Object.entries(backgroundWork)) {
        if (
          items.some(
            (item) =>
              item.status === 'starting' ||
              item.status === 'running' ||
              item.status === 'monitoring',
          )
        ) {
          void refreshBackgroundWork(sessionId).catch(() => {})
        }
      }
    }, 5_000)
    return () => window.clearInterval(timer)
  }, [client, phase, hasLiveBackgroundWork, backgroundWork, refreshBackgroundWork])

  useEffect(() => client?.service?.registerSaveGuard(() =>
    !persistenceTails.current.size && !checkpointCaptures.current.size &&
    !projectionPersistTimers.current.size && !responseForksInFlight.current.size &&
    !messageRewindsInFlight.current.size && !restartRequests.current.size &&
    ![...pendingSteers.current.values()].some((steers) => steers.length > 0)
  ), [client])

  // If the daemon restarted (epoch changed) across a reconnect, drop stale
  // local runtime entries so the next attach/send starts fresh.
  useEffect(() => {
    if (!client || phase !== 'connected') return
    const epoch = client.serverEpoch
    if (epoch && lastEpochRef.current && lastEpochRef.current !== epoch) {
      for (const entry of entries.current.values()) entry.unsubscribe()
      entries.current.clear()
      attachRequests.current.clear()
      pendingSteers.current.clear()
      setRuntimes({})
      setPermissions({})
      setUserInputs({})
      setBackgroundWork({})
    }
    if (epoch) lastEpochRef.current = epoch
  }, [client, phase, connectionCount])

  useEffect(() => {
    const current = entries.current
    const persistTimers = projectionPersistTimers.current
    for (const timer of persistTimers.values()) {
      window.clearTimeout(timer)
    }
    persistTimers.clear()
    attachRequests.current.clear()
    persistenceTails.current.clear()
    checkpointCaptures.current.clear()
    saveGenerations.current.clear()
    pendingSteers.current.clear()
    responseForksInFlight.current.clear()
    messageRewindsInFlight.current.clear()
    setRuntimes({})
    setPermissions({})
    setUserInputs({})
    setBackgroundWork({})
    setResponseForks({})
    setMessageRewinds({})
    return () => {
      for (const timer of persistTimers.values()) {
        window.clearTimeout(timer)
      }
      persistTimers.clear()
      for (const entry of current.values()) entry.unsubscribe()
      current.clear()
    }
  }, [client])

  const value = useMemo<RuntimeContextValue>(
    () => ({
      runtimes,
      restartingProviders,
      restartProvider,
      permissions,
      userInputs,
      backgroundWork,
      responseForks,
      messageRewinds,
      attachSession,
      sendPrompt,
      sendGoalOperation,
      steerPrompt,
      cancel,
      closeSession,
      removeQueuedMessage,
      respond,
      respondUserInput,
      refreshBackgroundWork,
      stopBackgroundWork,
      forkSessionFromResponse,
      rewindSessionToMessage,
      saveSession,
    }),
    [
      runtimes,
      restartingProviders,
      restartProvider,
      permissions,
      userInputs,
      backgroundWork,
      responseForks,
      messageRewinds,
      attachSession,
      sendPrompt,
      sendGoalOperation,
      steerPrompt,
      cancel,
      closeSession,
      removeQueuedMessage,
      respond,
      respondUserInput,
      refreshBackgroundWork,
      stopBackgroundWork,
      forkSessionFromResponse,
      rewindSessionToMessage,
      saveSession,
    ],
  )

  return <RuntimeContext.Provider value={value}>{children}</RuntimeContext.Provider>
}

function removeRecordKey<T>(record: Record<string, T>, key: string): Record<string, T> {
  if (!(key in record)) return record
  const next = { ...record }
  delete next[key]
  return next
}

/** The objective as a transcript notice: whole when short, elided past 120
 * characters — the chip tooltip and dialog carry the full text. */
function noticeObjective(objective: string): string {
  const characters = [...objective]
  if (characters.length <= 120) return objective
  return `${characters.slice(0, 119).join('').trimEnd()}…`
}

function queueSubmission(
  session: AgentSession,
  displayContent: string,
  providerPrompt: string,
  attachments: MessageAttachment[],
): AgentSession {
  return {
    ...session,
    updated_at: Math.floor(Date.now() / 1_000),
    queued_messages: [
      ...(session.queued_messages ?? []),
      {
        id: crypto.randomUUID(),
        content: providerPrompt,
        display_content: attachments.length || providerPrompt !== displayContent
          ? displayContent
          : null,
        attachments,
        created_at: Math.floor(Date.now() / 1_000),
      },
    ],
  }
}

export function useRuntime() {
  const context = useContext(RuntimeContext)
  if (!context) throw new Error('useRuntime must be used inside RuntimeProvider')
  return context
}

function mergeSessionSummary(previous: AgentSession, next: AgentSession): AgentSession {
  return {
    ...previous,
    title: next.title,
    auto_title: next.auto_title,
    project_id: next.project_id,
    workspace: next.workspace,
    provider: next.provider,
    model: next.model,
    runtime_mode: next.runtime_mode,
    reasoning_effort: next.reasoning_effort,
    service_tier: next.service_tier,
    context_window: next.context_window,
    agent_preset: next.agent_preset,
    thread_goal: next.thread_goal,
    queued_messages: next.queued_messages,
    status: next.status,
    updated_at: next.updated_at,
    last_reply_at: next.last_reply_at,
    provider_cursor: next.provider_cursor,
    context_usage: next.context_usage,
    runtime_event_cursor: next.runtime_event_cursor,
  }
}

function runtimeEventAlreadyApplied(session: AgentSession, event: SequencedEvent) {
  const cursor = session.runtime_event_cursor
  return Boolean(
    cursor
      && cursor.runtime_id === event.runtimeId
      && cursor.epoch === event.epoch
      && cursor.sequence >= event.sequence,
  )
}

function publicRuntime(runtime: RuntimeEntry): RuntimeSummary {
  return {
    runtimeId: runtime.runtimeId,
    supportsSteer: runtime.supportsSteer,
    starting: runtime.starting,
  }
}

function syntheticEvent(
  sessionId: string,
  runtimeId: string,
  kind: string,
  payload: unknown,
): SequencedEvent {
  return {
    sessionId,
    runtimeId,
    epoch: 'local',
    sequence: 0,
    event: { kind, payload: payload as never },
  }
}

function providerName(provider: AgentSession['provider']) {
  return (
    {
      amp: 'Amp',
      antigravity: 'Antigravity',
      claude: 'Claude Code',
      codex: 'Codex',
      cursor: 'Cursor Agent',
      deepSeek: 'DeepSeek Harness',
      fx: 'Fx',
      openCode: 'OpenCode',
      grok: 'Grok',
      kimi: 'Kimi',
      ohMyPi: 'Oh My Pi',
      pi: 'Pi',
    } as const
  )[provider]
}

function errorMessage(error: unknown) {
  return error instanceof Error ? error.message : String(error)
}

const MAX_BACKGROUND_OUTPUT_CHARS = 512 * 1024
const MAX_SETTLED_BACKGROUND_ITEMS = 24

function decodeBackgroundWorkEvent(payload: unknown): BackgroundWorkEvent | null {
  const value = asObject(payload)
  if (!value || typeof value.type !== 'string') return null
  if (value.type === 'outputDelta') {
    const key = backgroundKey(value.key)
    return key && typeof value.delta === 'string'
      ? { type: 'outputDelta', key, delta: value.delta }
      : null
  }
  if (value.type === 'stopFailed') {
    const key = backgroundKey(value.key)
    return key && typeof value.message === 'string'
      ? { type: 'stopFailed', key, message: value.message }
      : null
  }
  if (value.type === 'upsert') {
    const item = backgroundItem(value.item ?? value.data ?? value['0'] ?? value)
    return item ? { type: 'upsert', item } : null
  }
  if (value.type === 'reconcileProcesses' || value.type === 'reconcileLive') {
    const rawItems = value.items ?? value.data ?? value['0']
    const items = Array.isArray(rawItems)
      ? rawItems.map(backgroundItem).filter((item): item is BackgroundWorkItem => Boolean(item))
      : []
    return { type: value.type, items }
  }
  if (value.type === 'stopRequested') {
    const key = backgroundKey(value.key ?? value.data ?? value['0'] ?? value)
    return key ? { type: 'stopRequested', key } : null
  }
  return null
}

function reduceBackgroundWork(
  current: BackgroundWorkItem[],
  event: BackgroundWorkEvent,
): BackgroundWorkItem[] {
  let next = current.map((item) => ({ ...item, key: { ...item.key } }))
  if (event.type === 'upsert') {
    next = upsertBackgroundItem(next, event.item)
  } else if (event.type === 'outputDelta') {
    next = next.map((item) => sameBackgroundKey(item.key, event.key)
      ? {
          ...item,
          output: boundBackgroundOutput(`${item.output ?? ''}${event.delta}`),
          outputTruncated: item.outputTruncated
            || `${item.output ?? ''}${event.delta}`.length > MAX_BACKGROUND_OUTPUT_CHARS,
          updatedAtMs: Date.now(),
        }
      : item)
  } else if (event.type === 'reconcileProcesses') {
    next = reconcileBackgroundItems(next, event.items, false)
  } else if (event.type === 'reconcileLive') {
    next = reconcileBackgroundItems(next, event.items, true)
  } else if (event.type === 'stopRequested') {
    next = next.map((item) => sameBackgroundKey(item.key, event.key)
      ? { ...item, status: 'stopping', updatedAtMs: Date.now() }
      : item)
  } else {
    next = next.map((item) => {
      if (!sameBackgroundKey(item.key, event.key) || !isLiveBackgroundStatus(item.status)) {
        return item
      }
      return {
        ...item,
        detail: event.message,
        status: item.key.kind === 'monitor' ? 'monitoring' : 'running',
        updatedAtMs: Date.now(),
      }
    })
  }
  return trimSettledBackgroundItems(next)
}

function upsertBackgroundItem(
  current: BackgroundWorkItem[],
  incoming: BackgroundWorkItem,
): BackgroundWorkItem[] {
  const index = current.findIndex((item) => sameBackgroundKey(item.key, incoming.key))
  const existing = index >= 0 ? current[index] : undefined
  if (
    incoming.key.kind !== 'subagent'
    && !incoming.background
    && !existing?.background
    && !isLiveBackgroundStatus(incoming.status)
  ) {
    return existing ? current.filter((_, itemIndex) => itemIndex !== index) : current
  }
  const output = incoming.output == null
    ? existing?.output ?? null
    : boundBackgroundOutput(incoming.output)
  const merged: BackgroundWorkItem = existing
    ? {
        ...existing,
        ...incoming,
        title: incoming.title || existing.title,
        detail: incoming.detail ?? existing.detail,
        command: incoming.command ?? existing.command,
        cwd: incoming.cwd ?? existing.cwd,
        output,
        outputTruncated: incoming.output == null
          ? existing.outputTruncated
          : incoming.outputTruncated || incoming.output.length > MAX_BACKGROUND_OUTPUT_CHARS,
        startedAtMs: Math.min(existing.startedAtMs, incoming.startedAtMs),
        updatedAtMs: Math.max(existing.updatedAtMs, incoming.updatedAtMs),
        durationMs: incoming.durationMs ?? existing.durationMs,
        exitCode: incoming.exitCode ?? existing.exitCode,
        background: existing.background || incoming.background,
        canStop: isLiveBackgroundStatus(incoming.status)
          ? existing.canStop || incoming.canStop
          : false,
        controlId: incoming.controlId ?? existing.controlId,
        originActivityId: incoming.originActivityId ?? existing.originActivityId,
        role: incoming.role ?? existing.role,
        model: incoming.model ?? existing.model,
        parentId: incoming.parentId ?? existing.parentId,
        status: existing.status === 'stopping' && isStoppableBackgroundStatus(incoming.status)
          ? 'stopping'
          : incoming.status,
      }
    : {
        ...incoming,
        output,
        outputTruncated: incoming.outputTruncated
          || (incoming.output?.length ?? 0) > MAX_BACKGROUND_OUTPUT_CHARS,
      }
  if (index < 0) return [...current, merged]
  const next = [...current]
  next[index] = merged
  return next
}

function reconcileBackgroundItems(
  current: BackgroundWorkItem[],
  incoming: BackgroundWorkItem[],
  allKinds: boolean,
): BackgroundWorkItem[] {
  const present = new Set(incoming.map((item) => backgroundKeyId(item.key)))
  let next = current.map((item) => {
    const includedKind = allKinds || item.key.kind !== 'subagent'
    if (
      includedKind
      && item.background
      && isLiveBackgroundStatus(item.status)
      && !present.has(backgroundKeyId(item.key))
    ) {
      return { ...item, status: 'lost' as const, canStop: false, updatedAtMs: Date.now() }
    }
    return item
  })
  for (const item of incoming) next = upsertBackgroundItem(next, item)
  return next
}

function markBackgroundWorkLost(current: BackgroundWorkItem[]): BackgroundWorkItem[] {
  return current.map((item) => isLiveBackgroundStatus(item.status)
    ? { ...item, status: 'lost', canStop: false, updatedAtMs: Date.now() }
    : item)
}

function trimSettledBackgroundItems(items: BackgroundWorkItem[]): BackgroundWorkItem[] {
  const settled = items.filter((item) => !isLiveBackgroundStatus(item.status))
  if (settled.length <= MAX_SETTLED_BACKGROUND_ITEMS) return items
  const remove = new Set(
    settled
      .slice(0, settled.length - MAX_SETTLED_BACKGROUND_ITEMS)
      .map((item) => backgroundKeyId(item.key)),
  )
  return items.filter((item) => !remove.has(backgroundKeyId(item.key)))
}

function backgroundItem(value: unknown): BackgroundWorkItem | null {
  const item = asObject(value)
  const key = backgroundKey(item?.key)
  if (
    !item
    || !key
    || typeof item.title !== 'string'
    || !isBackgroundStatus(item.status)
  ) return null
  return item as unknown as BackgroundWorkItem
}

function backgroundKey(value: unknown): BackgroundWorkKey | null {
  const key = asObject(value)
  if (!key || !isBackgroundKind(key.kind) || typeof key.providerId !== 'string') return null
  return { kind: key.kind, providerId: key.providerId }
}

function asObject(value: unknown): Record<string, unknown> | null {
  return value != null && typeof value === 'object' && !Array.isArray(value)
    ? value as Record<string, unknown>
    : null
}

function backgroundKeyId(key: BackgroundWorkKey) {
  return `${key.kind}:${key.providerId}`
}

function sameBackgroundKey(left: BackgroundWorkKey, right: BackgroundWorkKey) {
  return left.kind === right.kind && left.providerId === right.providerId
}

function isBackgroundKind(value: unknown): value is BackgroundWorkKind {
  return value === 'process' || value === 'monitor' || value === 'subagent'
}

function isBackgroundStatus(value: unknown): value is BackgroundWorkStatus {
  return [
    'starting',
    'running',
    'monitoring',
    'stopping',
    'completed',
    'failed',
    'stopped',
    'lost',
  ].includes(String(value))
}

function isLiveBackgroundStatus(status: BackgroundWorkStatus) {
  return status === 'starting'
    || status === 'running'
    || status === 'monitoring'
    || status === 'stopping'
}

function isStoppableBackgroundStatus(status: BackgroundWorkStatus) {
  return status === 'starting' || status === 'running' || status === 'monitoring'
}

function boundBackgroundOutput(output: string) {
  return output.length > MAX_BACKGROUND_OUTPUT_CHARS
    ? output.slice(output.length - MAX_BACKGROUND_OUTPUT_CHARS)
    : output
}
