import { navigateTo } from './router'
import { useQueryClient } from '@tanstack/react-query'
import {
  turnContext,
  startComputerTask,
  readLiveOptions,
  mergeSessionEdits,
  liveOptions,
  liveOptionsChanged,
  ServerScopeMap,
  SessionUpdates,
  canStopBackgroundWork,
  createBackgroundWorkReplay,
  restoreSubagents,
  isLiveBackgroundStatus,
  markBackgroundWorkLost,
  reduceBackgroundWork,
  type BackgroundWorkItem,
  type BackgroundWorkUpdate,
  mergeLivePlanUsage,
  restoredChallenges,
  type AgentSession,
  type DaemonSettings,
  type GoalOperation,
  type MessageAttachment,
  type QueuedMessage,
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
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from 'react'
import { toast } from '@ui-sdk/react/toast'
import { daemonScopeKey } from './connection'
import { useDaemon } from './daemon-context'
import { translate, useI18n } from './i18n'
import {
  attachSession as attachDaemonSession,
  beginTurn,
  daemonKeys,
  hydrateSession,
  loadDaemonSettings,
  loadTaskState,
  materializeWorktree,
  persistSession,
  probeProvider,
  sessionCwd,
  type RuntimeAttachment,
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
  'backgroundWork',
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
  optionsRevision?: number
  restartWhenIdle?: boolean
  awaitingText?: boolean
  permission?: PendingPermission
  userInput?: PendingUserInput
  lastDriverError: string | null
  unsubscribe: () => void
}

type SessionEdit = AgentSession | Pick<AgentSession, 'id' | 'title'>

interface RuntimeContextValue {
  restartingProviders: ReadonlySet<ProviderKind>
  restartProvider: (provider: ProviderKind) => Promise<void>
  runtimes: Record<string, RuntimeSummary>
  permissions: Record<string, PendingPermission | undefined>
  userInputs: Record<string, PendingUserInput | undefined>
  backgroundWork: Record<string, BackgroundWorkItem[]>
  responseForks: Record<string, number | undefined>
  attachSession: (session: AgentSession) => Promise<boolean>
  sendPrompt: (
    session: AgentSession,
    prompt: string,
    attachments?: MessageAttachment[],
    providerPromptOverride?: string,
    queuedMessageId?: string,
  ) => Promise<void>
  steerPrompt: (
    session: AgentSession,
    prompt: string,
    attachments?: MessageAttachment[],
    providerPromptOverride?: string,
    queuedMessage?: QueuedMessage,
  ) => Promise<void>
  sendGoalOperation: (session: AgentSession, operation: GoalOperation) => Promise<void>
  cancel: (sessionId: string, observedTurn?: string | null) => Promise<void>
  closeSession: (sessionId: string) => Promise<void>
  removeQueuedMessage: (sessionId: string, messageId: string) => Promise<void>
  respond: (sessionId: string, requestId: string, optionId: string, observed?: PendingPermission) => Promise<void>
  respondUserInput: (
    sessionId: string,
    requestId: string,
    answers: UserInputAnswer[],
    observed?: PendingUserInput,
  ) => Promise<void>
  refreshBackgroundWork: (sessionId: string) => Promise<void>
  stopBackgroundWork: (sessionId: string, item: BackgroundWorkItem) => Promise<void>
  forkSessionFromResponse: (
    session: AgentSession,
    turnCount: number,
  ) => Promise<AgentSession>
  saveSession: (session: SessionEdit, project?: Project) => Promise<AgentSession>
}

const RuntimeContext = createContext<RuntimeContextValue | null>(null)

class WebRuntimeBucket {
  readonly entries = new Map<string, RuntimeEntry>()
  readonly attachRequests = new Map<string, Promise<boolean>>()
  readonly persistenceTails = new Map<string, Promise<AgentSession>>()
  readonly settlingTurns = new Map<string, Promise<AgentSession>>()
  readonly projectionPersistTimers = new Map<string, number>()
  readonly saveGenerations = new Map<string, number>()
  readonly optionChanges = new SessionUpdates()
  readonly pendingSteers = new Map<
    string,
    Array<{
      providerPrompt: string
      displayContent: string
      attachments: MessageAttachment[]
    }>
  >()
  readonly responseForksInFlight = new Map<string, number>()
  readonly restartRequests = new Set<ProviderKind>()
  lastEpoch: string | null = null

  isSettled(): boolean {
    return (
      !this.optionChanges.busy &&
      !this.persistenceTails.size &&
      !this.settlingTurns.size &&
      !this.projectionPersistTimers.size &&
      !this.responseForksInFlight.size &&
      !this.restartRequests.size &&
      ![...this.pendingSteers.values()].some((steers) => steers.length > 0)
    )
  }

  resetForEpoch(): void {
    for (const entry of this.entries.values()) entry.unsubscribe()
    this.entries.clear()
    this.attachRequests.clear()
    this.pendingSteers.clear()
  }

  dispose(): void {
    for (const timer of this.projectionPersistTimers.values()) {
      window.clearTimeout(timer)
    }
    this.projectionPersistTimers.clear()
    for (const entry of this.entries.values()) entry.unsubscribe()
    this.entries.clear()
    this.attachRequests.clear()
    this.persistenceTails.clear()
    this.settlingTurns.clear()
    this.saveGenerations.clear()
    this.pendingSteers.clear()
    this.responseForksInFlight.clear()
    this.restartRequests.clear()
    this.lastEpoch = null
  }
}

export function RuntimeProvider({ children }: { children: ReactNode }) {
  const { client, config, phase, connectionCount } = useDaemon()
  const scopeKey = daemonScopeKey(config)
  const { locale } = useI18n()
  const localeRef = useRef(locale)
  useLayoutEffect(() => { localeRef.current = locale }, [locale])
  const queryClient = useQueryClient()
  const buckets = useRef(new ServerScopeMap<WebRuntimeBucket>())
  const activeBucket = buckets.current.getOrCreate(scopeKey, () => new WebRuntimeBucket())
  const activeBucketRef = useRef(activeBucket)
  activeBucketRef.current = activeBucket
  const entries = useMemo(() => ({ get current() { return activeBucketRef.current.entries } }), [])
  const attachRequests = useMemo(() => ({ get current() { return activeBucketRef.current.attachRequests } }), [])
  const persistenceTails = useMemo(() => ({ get current() { return activeBucketRef.current.persistenceTails } }), [])
  const settlingTurns = useMemo(() => ({ get current() { return activeBucketRef.current.settlingTurns } }), [])
  const projectionPersistTimers = useMemo(() => ({ get current() { return activeBucketRef.current.projectionPersistTimers } }), [])
  const saveGenerations = useMemo(() => ({ get current() { return activeBucketRef.current.saveGenerations } }), [])
  const sendPromptRef = useRef<RuntimeContextValue['sendPrompt'] | null>(null)
  const steerPromptRef = useRef<RuntimeContextValue['steerPrompt'] | null>(null)
  const optionChanges = useMemo(() => ({ get current() { return activeBucketRef.current.optionChanges } }), [])
  const pendingSteers = useMemo(() => ({ get current() { return activeBucketRef.current.pendingSteers } }), [])
  const responseForksInFlight = useMemo(() => ({ get current() { return activeBucketRef.current.responseForksInFlight } }), [])
  const restartRequests = useMemo(() => ({ get current() { return activeBucketRef.current.restartRequests } }), [])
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

  // Do not expose controls from the previous daemon during the first
  // render of a new connection. Subscription cleanup runs after commit.
  const [runtimeClient, setRuntimeClient] = useState(client)
  if (runtimeClient !== client) {
    setRuntimeClient(client)
    setRuntimes({})
    setPermissions({})
    setUserInputs({})
    setBackgroundWork({})
    setResponseForks({})
    setRestartingProviders(new Set())
  }

  const cacheSession = useCallback(
    (session: AgentSession, project?: Project, streamingOnly = false) => {
      if (!config) return
      const previous = queryClient.getQueryData<AgentSession>(
        daemonKeys.session(scopeKey, session.id),
      )
      queryClient.setQueryData(
        daemonKeys.session(scopeKey, session.id),
        session,
      )
      // During high-frequency streaming deltas, avoid rewriting the global
      // taskState array unless a sidebar-visible summary field actually changed.
      if (streamingOnly && !project && previous && !summaryChanged(previous, session)) {
        return
      }
      queryClient.setQueryData<TaskState>(
        daemonKeys.taskState(scopeKey),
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
    (session: AgentSession) => {
      if (!client) {
        return Promise.reject(new Error(translate(localeRef.current, 'errors.daemon_disconnected')))
      }
      const origin = client.generation
      const previous = persistenceTails.current.get(session.id)
      const operation = (previous ?? Promise.resolve(session))
        .catch(() => session)
        .then(async () => {
          if (!client.connected || client.generation !== origin) throw new Error('Host connection changed')
          const saved = await persistSession(client, session)
          if (!client.connected || client.generation !== origin) throw new Error('Host connection changed')
          return saved
        })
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
          daemonKeys.session(scopeKey, sessionId),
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
    async (edit: SessionEdit, project?: Project) => {
      if (!client || phase !== 'connected' || !config) {
        throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      }
      const key = daemonKeys.session(scopeKey, edit.id)
      const current = () => queryClient.getQueryData<AgentSession>(key)
      const base = current()
      return optionChanges.current.run(edit.id, async () => {
        // Sidebar projections omit access settings, queue, and transcript.
        // Never use the list defaults to apply options on a title edit.
        let previous = current()
        let session: AgentSession
        if ('provider' in edit) {
          session = previous && base ? mergeSessionEdits(previous, base, edit) : edit
        } else {
          const hydrated = previous ?? await hydrateSession(client, edit.id)
          previous = current() ?? hydrated ?? undefined
          if (!previous) throw new Error(translate(localeRef.current, 'errors.task_not_loaded'))
          session = { ...previous, title: edit.title, updated_at: Math.floor(Date.now() / 1000) }
        }
        const generation = (saveGenerations.current.get(session.id) ?? 0) + 1
        saveGenerations.current.set(session.id, generation)
        if (previous) cacheSession(session, project)
        const runtime = entries.current.get(session.id)
        let applied = false
        try {
          if (runtime && previous) {
            let restart = previous.provider !== session.provider || previous.agent_preset !== session.agent_preset
            if (!restart && !runtime.restartWhenIdle && liveOptionsChanged(previous, session)) {
              const response = await client.request(
                { type: 'applyOptions', options: liveOptions(session) },
                session.id,
                runtime.runtimeId,
              )
              if (response.type === 'optionsApplied') runtime.optionsRevision = response.revision
              applied = response.type === 'optionsApplied' && response.applied
              restart = !applied
            }
            if (restart && entries.current.get(session.id) === runtime) {
              if (client.daemonInfo?.capabilities.includes('daemonRuntime') || current()?.turns.at(-1)?.status === 'running') runtime.restartWhenIdle = true
              else {
                await client.request({ type: 'closeSession' }, session.id, runtime.runtimeId)
                if (entries.current.get(session.id) === runtime) removeRuntime(session.id)
              }
            }
          }
          const snapshot = current()
          const saved = await persistOrdered(snapshot ?? session)
          if (saveGenerations.current.get(session.id) === generation && current() === snapshot) {
            cacheSession(saved, project)
          }
          return current() ?? saved
        } catch (error) {
          const latest = current()
          if (applied && runtime) {
            // The driver already changed access mode. A failed projection
            // write must not advertise the previous mode on a live process.
            runtime.restartWhenIdle = true
          } else if (previous && latest && saveGenerations.current.get(session.id) === generation) {
            cacheSession(mergeSessionEdits(latest, session, previous))
          }
          throw error
        } finally {
          if (saveGenerations.current.get(session.id) === generation) saveGenerations.current.delete(session.id)
        }
      })
    },
    [client, config, phase, queryClient, cacheSession, persistOrdered, removeRuntime],
  )

  const finishSettledTurn = useCallback(
    (settled: AgentSession) => {
      if (!config || client?.daemonInfo?.capabilities.includes('daemonRuntime') || settlingTurns.current.has(settled.id)) return
      const key = daemonKeys.session(scopeKey, settled.id)
      const snapshot = queryClient.getQueryData<AgentSession>(key)
      const operation = persistOrdered(settled)
      settlingTurns.current.set(settled.id, operation)
      void operation
        .then(async (saved) => {
          if (settlingTurns.current.get(saved.id) !== operation) return
          // Let the next queued turn start once the completed turn is saved.
          settlingTurns.current.delete(saved.id)
          // Accept the daemon's merged queue unless a newer edit or runtime
          // event has already replaced the saved projection.
          const current = queryClient.getQueryData<AgentSession>(key)
          if (current === snapshot) cacheSession(saved)
          const latest = current === snapshot ? saved : current
          if (saved.status !== 'idle' || latest?.status !== 'idle') return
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
          if (settlingTurns.current.get(settled.id) === operation) {
            settlingTurns.current.delete(settled.id)
          }
        })
    },
    [client, config, queryClient, persistOrdered, cacheSession],
  )

  const subscribe = useCallback(
    function subscribe(session: AgentSession, runtimeId: string, attachment?: RuntimeAttachment): RuntimeEntry {
      if (!client || !config) {
        throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      }
      const entry: RuntimeEntry = {
        runtimeId,
        supportsSteer: attachment?.supportsSteer ?? false,
        starting: !attachment,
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
      const workReplay = createBackgroundWorkReplay(session.id, runtimeId)
      const restore = (snapshot: AgentSession, attached: RuntimeAttachment) => {
        if (entries.current.get(session.id) !== entry) return
        const items = attached.subagents && workReplay.restore(attached.subagents)
        if (items) {
          setBackgroundWork((values) => {
            if (!items.length && !values[session.id]?.length) return values
            return { ...values, [session.id]: restoreSubagents(values[session.id] ?? [], items) }
          })
        }
        if (attached.pendingChallenges || snapshot.turns.at(-1)?.status !== 'running') {
          const { permission, userInput } = restoredChallenges(snapshot, runtimeId, attached.pendingChallenges ?? [])
          applyChallenges(permission ?? null, userInput ?? null)
        }
      }
      if (attachment) restore(session, attachment)
      const pendingDeltaQueue: SequencedEvent[] = []
      let flushTimer: number | null = null

      const commitWork = (work: BackgroundWorkUpdate[]) => {
        if (!work.length) return
        setBackgroundWork((values) => {
          const items = work.reduce(reduceBackgroundWork, values[session.id] ?? [])
          if (!items.length && !values[session.id]?.length) return values
          return { ...values, [session.id]: items }
        })
      }

      const flushPendingDeltas = () => {
        if (flushTimer !== null) {
          window.clearTimeout(flushTimer)
          flushTimer = null
        }
        if (pendingDeltaQueue.length === 0) return
        const batch = pendingDeltaQueue.splice(0, pendingDeltaQueue.length)
        const key = daemonKeys.session(scopeKey, session.id)
        const current = queryClient.getQueryData<AgentSession>(key)
        const filtered: SequencedEvent[] = []
        const work: BackgroundWorkUpdate[] = []
        for (const event of batch) {
          if (client.serverEpoch && event.epoch !== client.serverEpoch) continue
          const update = workReplay.read(event)
          if (update) work.push(update)
          if (current && !runtimeEventAlreadyApplied(current, event)) filtered.push(event)
        }
        commitWork(work)
        if (!current || !filtered.length) return
        const result = reduceRuntimeEventBatch(current, filtered, undefined, entry.lastDriverError)
        cacheSession(result.session, undefined, true)
        if (!client.daemonInfo?.capabilities.includes('providerReceipts')) scheduleProjectionPersist(session.id)
      }

      const rawUnsubscribe = client.subscribe(session.id, runtimeId, (event) => {
        if (event.event.kind === 'computerUseUpdated') return
        if (entries.current.get(session.id) !== entry) return
        if (event.event.kind === 'turnStarted') entry.awaitingText = true
        const firstText = entry.awaitingText && event.event.kind === 'textDelta' && Boolean(event.event.payload)
        if (firstText) entry.awaitingText = false
        if (!firstText && BATCHABLE_EVENT_KINDS.has(event.event.kind)) {
          pendingDeltaQueue.push(event)
          if (flushTimer === null) {
            flushTimer = window.setTimeout(flushPendingDeltas, STREAM_FRAME_INTERVAL_MS)
          }
          return
        }

        flushPendingDeltas()

        if (client.serverEpoch && event.epoch !== client.serverEpoch) return
        const work = workReplay.read(event)
        if (work) commitWork([work])
        const key = daemonKeys.session(scopeKey, session.id)
        let current = queryClient.getQueryData<AgentSession>(key)
        if (!current || runtimeEventAlreadyApplied(current, event)) {
          if (event.event.kind === 'processExited') removeRuntime(session.id)
          return
        }
        if (event.event.kind === 'connected' || event.event.kind === 'turnStarted' || event.event.kind === 'turnFinished') {
          entry.lastDriverError = null
        } else if (event.event.kind === 'error' && typeof event.event.payload === 'string') {
          entry.lastDriverError = event.event.payload
        } else if (event.event.kind === 'planUsageUpdated') {
          const incoming = event.event.payload as PlanUsage
          queryClient.setQueryData<PlanUsage | null>(
            daemonKeys.planUsage(scopeKey, current.provider),
            (previous) => mergeLivePlanUsage(previous, incoming),
          )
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
            if (!client.daemonInfo?.capabilities.includes('daemonRuntime') && !hasRunningTurn && current.status === 'idle') {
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
        if (!client.daemonInfo?.capabilities.includes('providerReceipts')) scheduleProjectionPersist(session.id)
        if (event.event.kind === 'requestResolved') {
          const id = (event.event.payload as {requestId: string}).requestId
          if (entry.permission?.requestId === id) result.permission = null
          if (entry.userInput?.requestId === id) result.userInput = null
        }
        applyChallenges(result.permission, result.userInput)
        if (result.error) toast.error(result.error)
        if (result.queueReady) finishSettledTurn(result.session)
        if (result.settled) {
          const projectionTimer = projectionPersistTimers.current.get(session.id)
          if (projectionTimer !== undefined) {
            window.clearTimeout(projectionTimer)
            projectionPersistTimers.current.delete(session.id)
          }
          const activeRuntime = entries.current.get(session.id)
          if (activeRuntime && client.connected && !client.daemonInfo?.capabilities.includes('daemonRuntime')) {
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
              const generation = client.generation
              const notification = new Notification(title, {
                body:
                  result.session.status === 'failed'
                    ? translate(localeRef.current, 'session.stopped')
                    : translate(localeRef.current, 'session.turn_completed'),
              })
              notification.onclick = () => {
                notification.close()
                if (!client.connected || client.generation !== generation) return
                window.focus()
                void hydrateSession(client, session.id).then((fresh) => {
                  if (!fresh || client.generation !== generation || !client.connected) return
                  client.reconcileSession(fresh.id)
                  navigateTo({ kind: 'chat', sessionId: fresh.id })
                }).catch(() => {})
              }
            } catch {
              // ignore notification failures
            }
          }
          void Promise.all([
            queryClient.invalidateQueries({
              queryKey: ['daemon', scopeKey, 'workspace'],
            }),
            queryClient.invalidateQueries({
              queryKey: ['daemon', scopeKey, 'workspace-repositories'],
            }),
            queryClient.invalidateQueries({
              queryKey: ['daemon', scopeKey, 'workspace-tree'],
            }),
            queryClient.invalidateQueries({
              queryKey: ['daemon', scopeKey, 'workspace-file'],
            }),
            queryClient.invalidateQueries({
              queryKey: ['daemon', scopeKey, 'workspace-diff'],
            }),
            queryClient.invalidateQueries({
              queryKey: daemonKeys.composerSources(scopeKey),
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
            subscribe(snapshot, attached.runtimeId, attached)
          }
        } else {
          restore(snapshot, attached)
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
        const key = daemonKeys.session(scopeKey, session.id)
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
        const live = await readLiveOptions(client, session.id, attached.runtimeId)
        if (!client.connected || entries.current.has(session.id)) return entries.current.has(session.id)
        let current = queryClient.getQueryData<AgentSession>(key) ?? session
        if (live && !live.restartRequired) {
          current = { ...current, ...live.fields }
          cacheSession(current)
        }
        const runtime = subscribe(current, attached.runtimeId, attached)
        if (entries.current.get(session.id) !== runtime) return false
        if (live) {
          runtime.optionsRevision = live.revision
          runtime.restartWhenIdle = live.restartRequired
          return true
        }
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
    [cacheSession, client, config, phase, queryClient, subscribe],
  )

  // Subscribe before starting. A competing client may already own the
  // runtime, in which case the host returns that generation for attachment.
  const startRuntime = useCallback(
    async (session: AgentSession, project: Project, binary: string, expectedRuntimeId?: string) => {
      if (!client) throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      const runtimeId = crypto.randomUUID()
      const runtime = subscribe(session, runtimeId)
      const response = await client.request(
        {
          ...(client.daemonInfo?.capabilities.includes('daemonRuntime')
            ? { type: 'startTask' as const, projectId: project.id, expectedRuntimeId }
            : { type: 'start' as const }),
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
            computerUseEnabled: (import.meta.env.DEV || import.meta.env.VITE_LAUNCHER_DEV === '1') &&
              startComputerTask(client, session.provider, session.id),
            providerCursor: client.daemonInfo?.capabilities.includes('daemonRuntime') ? null : session.provider_cursor as never,
          },
        },
        session.id,
        runtimeId,
      )
      if (response.type === 'sessionRuntime' && response.runtimeId && entries.current.get(session.id) === runtime) {
        runtime.unsubscribe()
        return subscribe(session, response.runtimeId, { ...response, runtimeId: response.runtimeId })
      }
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
  useEffect(() => {
    liveWork.current = backgroundWork
  }, [backgroundWork])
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
        queryClient.setQueryData(daemonKeys.provider(scopeKey, provider, override), probe)
        writeProviderProbeCache(browserProviderProbeStorage(), scopeKey, provider, override, probe)
        // List rows omit the workspace and provider cursor. Recover any
        // evicted session detail before taking the final busy-state snapshot.
        const sessions = state.sessions.filter((session) => session.provider === provider)
        await Promise.all(sessions.filter((session) => entries.current.has(session.id)).map(async ({ id }) => {
          const key = daemonKeys.session(scopeKey, id)
          const cached = queryClient.getQueryData<AgentSession>(key)
          if (cached && cached.detail_loaded !== false) return
          const detail = await hydrateSession(client, id)
          const latest = queryClient.getQueryData<AgentSession>(key)
          if (detail && (!latest || latest.detail_loaded === false)) queryClient.setQueryData(key, detail)
        }))
        const targets = []
        for (const summary of sessions) {
          const session = queryClient.getQueryData<AgentSession>(
            daemonKeys.session(scopeKey, summary.id),
          ) ?? summary
          const entry = entries.current.get(session.id)
          if (
            session.provider !== provider || entry?.starting ||
            !['idle', 'failed'].includes(summary.status) ||
            !['idle', 'failed'].includes(session.status) ||
            session.turns.at(-1)?.status === 'running' ||
            attachRequests.current.has(session.id) || saveGenerations.current.has(session.id) ||
            responseForksInFlight.current.has(session.id) ||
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
          const started = startRuntime(session, project, binary, entry.runtimeId)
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
          queryKey: [...daemonKeys.providers(scopeKey), 'inspect', provider],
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
    ) => {
      if (!client || !config || phase !== 'connected') {
        throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      }
      const prompt = attachments.some((a) => a.tag) ? rawPrompt : rawPrompt.trim()
      if (!prompt && attachments.length === 0) return
      const providerPrompt = providerPromptOverride === undefined
        ? [
            prompt,
            attachments.filter((attachment) => !attachment.tag).map((attachment) => `@${attachment.mention}`).join(' '),
          ]
            .filter(Boolean)
            .join(' ')
        : attachments.some((a) => a.tag) ? providerPromptOverride : providerPromptOverride.trim()
      await optionChanges.current.ready(inputSession.id)
      const currentSession = queryClient.getQueryData<AgentSession>(
        daemonKeys.session(scopeKey, inputSession.id),
      ) ?? inputSession
      if (queuedMessageId && (currentSession.status !== 'idle' ||
        currentSession.queued_messages?.[0]?.id !== queuedMessageId ||
        settlingTurns.current.has(currentSession.id))) return
      const active = entries.current.get(currentSession.id)
      if (currentSession.status === 'background' && steerPromptRef.current
          && active?.supportsSteer && !active.restartWhenIdle) {
        await steerPromptRef.current(currentSession, prompt, attachments, providerPrompt)
        return
      }
      if (
        currentSession.status === 'connecting' ||
        currentSession.status === 'working' ||
        currentSession.status === 'waiting' ||
        currentSession.status === 'background' ||
        settlingTurns.current.has(currentSession.id)
      ) {
        const queued = queueSubmission(currentSession, prompt, providerPrompt, attachments)
        cacheSession(queued)
        await persistOrdered(queued)
        return
      }

      if (!entries.current.has(currentSession.id)) {
        await attachSession(currentSession)
      }

      let runtime = entries.current.get(currentSession.id)
      const managed = client.daemonInfo?.capabilities.includes('daemonRuntime')
      const expectedRuntimeId = runtime?.restartWhenIdle ? runtime.runtimeId : undefined
      if (runtime?.restartWhenIdle) {
        if (!managed) await client.request({ type: 'closeSession' }, currentSession.id, runtime.runtimeId)
        if (entries.current.get(currentSession.id) !== runtime) throw new Error('Runtime changed during restart')
        removeRuntime(currentSession.id)
        runtime = undefined
      }
      let session = beginTurn(currentSession, prompt, attachments, queuedMessageId, providerPrompt)
      cacheSession(session)
      // The ids ride along with the prompt so every other client attached to
      // the runtime mirrors this turn and its user message under the same rows.
      const submittedTurn = session.turns.at(-1)
      const submittedMessage = session.messages.find(
        (message) => message.turn_id === submittedTurn?.id && message.role === 'user',
      )

      let project: Project | undefined
      let startup: { probe: ProviderProbe; settings: DaemonSettings } | null = null
      try {
        if (!runtime || !client.daemonInfo?.capabilities.includes('providerReceipts')
          || session.workspace?.kind === 'newWorktree') {
          const state = await loadTaskState(client)
          const foundProject = state.projects.find((item) => item.id === currentSession.project_id)
          if (!foundProject) throw new Error(translate(localeRef.current, 'errors.task_project_not_found'))
          project = foundProject

          if (!runtime && !managed) {
            const settings = await queryClient.fetchQuery({
              queryKey: daemonKeys.settings(scopeKey),
              queryFn: () => loadDaemonSettings(client),
              staleTime: 60_000,
            })
            const binaryOverride = settings.provider_binary_overrides?.[currentSession.provider] ?? null
            const providerProbe = await queryClient.fetchQuery({
              queryKey: daemonKeys.provider(scopeKey, currentSession.provider, binaryOverride),
              queryFn: async () => {
                const data = await probeProvider(client, currentSession.provider, settings)
                writeProviderProbeCache(
                  browserProviderProbeStorage(),
                  scopeKey,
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
            { queryClient, address: scopeKey, projectlessRoot: state.projectlessRoot },
          )
          if (!client.daemonInfo?.capabilities.includes('daemonRuntime')) session = await persistOrdered(session)
          cacheSession(session)
        }
      } catch (error) {
        cacheSession(currentSession)
        throw error
      }

      try {
        if (!runtime) {
          runtime = await startRuntime(session, project!, startup?.probe.path ?? '', expectedRuntimeId)
        }
        await client.request(
          {
            type: 'prompt',
            prompt: providerPrompt,
            ...(client.daemonInfo?.capabilities.includes('providerReceipts')
              ? { context: { ...turnContext(session, prompt, attachments), revision: runtime.optionsRevision } } : {}),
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
        daemonKeys.session(scopeKey, inputSession.id),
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
          })
          window.setTimeout(() => {
            const cached = queryClient.getQueryData<AgentSession>(
              daemonKeys.session(scopeKey, currentSession.id),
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
      let binary = ''
      if (!client.daemonInfo?.capabilities.includes('daemonRuntime')) {
        const settings = await queryClient.fetchQuery({
          queryKey: daemonKeys.settings(scopeKey),
          queryFn: () => loadDaemonSettings(client),
          staleTime: 60_000,
        })
        const binaryOverride = settings.provider_binary_overrides?.[currentSession.provider] ?? null
        const providerProbe = await queryClient.fetchQuery({
          queryKey: daemonKeys.provider(scopeKey, currentSession.provider, binaryOverride),
          queryFn: async () => {
            const data = await probeProvider(client, currentSession.provider, settings)
            writeProviderProbeCache(
              browserProviderProbeStorage(),
              scopeKey,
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
        binary = providerProbe.path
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
        { queryClient, address: scopeKey, projectlessRoot: state.projectlessRoot },
      )
      session = await persistOrdered(session)
      cacheSession(session)
      try {
        const runtime = await startRuntime(session, project, binary)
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

  useLayoutEffect(() => { sendPromptRef.current = sendPrompt }, [sendPrompt])

  const steerPrompt = useCallback<RuntimeContextValue['steerPrompt']>(
    async (session, rawPrompt, attachments = [], providerPromptOverride, queuedMessage) => {
      if (!client || phase !== 'connected') {
        throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      }
      const prompt = attachments.some((a) => a.tag) ? rawPrompt : rawPrompt.trim()
      if (!prompt && attachments.length === 0) return
      const providerPrompt = providerPromptOverride === undefined
        ? [
            prompt,
            attachments.filter((attachment) => !attachment.tag).map((attachment) => `@${attachment.mention}`).join(' '),
          ].filter(Boolean).join(' ')
        : attachments.some((a) => a.tag) ? providerPromptOverride : providerPromptOverride.trim()
      await optionChanges.current.ready(session.id)
      const key = config && daemonKeys.session(scopeKey, session.id)
      const latest = () => key && queryClient.getQueryData<AgentSession>(key)
      const current = latest() ?? session
      if (queuedMessage && !current.queued_messages?.some((q) => q.id === queuedMessage.id)) return
      const runtime = entries.current.get(session.id)
      if (
        !runtime ||
        runtime.restartWhenIdle ||
        !runtime.supportsSteer ||
        session.status === 'connecting' ||
        session.status === 'idle' ||
        session.status === 'failed'
      ) {
        if (!queuedMessage || current.status === 'idle') {
          await sendPrompt(current, prompt, attachments, providerPrompt, queuedMessage?.id)
        }
        return
      }
      if (client.daemonInfo?.capabilities.includes('providerReceipts')) {
        const turnId = session.turns.at(-1)?.id
        if (!turnId) throw new Error('The active turn has ended')
        await client.request({
          type: 'steer', prompt: queuedMessage?.content ?? providerPrompt, turnId,
          context: { ...turnContext(current, '', []), revision: runtime.optionsRevision },
          submission: queuedMessage ?? {
            id: crypto.randomUUID(), content: providerPrompt,
            display_content: prompt, attachments, created_at: Math.floor(Date.now() / 1000),
          },
        }, session.id, runtime.runtimeId)
        return
      }
      // Legacy daemons cannot atomically promote a queue ID.
      if (queuedMessage) {
        const next = { ...current, queued_messages: current.queued_messages?.filter((q) => q.id !== queuedMessage.id) }
        await persistOrdered(next)
        const live = latest() ?? next
        cacheSession({ ...live, queued_messages: live.queued_messages?.filter((q) => q.id !== queuedMessage.id) })
      }
      const pending = pendingSteers.current.get(session.id) ?? []
      const item = { providerPrompt, displayContent: prompt, attachments }
      pending.push(item)
      pendingSteers.current.set(session.id, pending)
      try {
        await client.request({ type: 'steer', prompt: providerPrompt }, session.id, runtime.runtimeId)
      } catch (error) {
        const index = pending.indexOf(item)
        if (index !== -1) pending.splice(index, 1)
        throw error
      }
    },
    [client, phase, config, queryClient, cacheSession, persistOrdered, sendPrompt],
  )

  useLayoutEffect(() => { steerPromptRef.current = steerPrompt }, [steerPrompt])

  const removeQueuedMessage = useCallback(
    async (sessionId: string, messageId: string) => {
      if (!config) throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      const key = daemonKeys.session(scopeKey, sessionId)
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
    async (sessionId: string, observedTurn?: string | null) => {
      if (!client) throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      const runtime = entries.current.get(sessionId)
      if (!runtime) throw new Error(translate(localeRef.current, 'errors.no_live_runtime'))
      if (client.daemonInfo?.capabilities.includes('daemonRuntime')) {
        const session = config && queryClient.getQueryData<AgentSession>(daemonKeys.session(scopeKey, sessionId))
        const turn = session?.turns.at(-1)
        if (turn?.status === 'running' && (observedTurn === undefined || turn.id === observedTurn)) {
          await client.request({ type: 'cancelTurn', turnId: turn.id }, sessionId, runtime.runtimeId)
        }
        return
      }
      await client.request({ type: 'cancel' }, sessionId, runtime.runtimeId)
    },
    [client, config, queryClient],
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
      settlingTurns.current.delete(sessionId)
      const pendingPersistence = persistenceTails.current.get(sessionId)
      if (pendingPersistence) await pendingPersistence.catch(() => undefined)
      persistenceTails.current.delete(sessionId)
      saveGenerations.current.delete(sessionId)
      pendingSteers.current.delete(sessionId)
      setBackgroundWork((current) => removeRecordKey(current, sessionId))
    },
    [client, phase, removeRuntime],
  )

  const markWorking = useCallback((sessionId: string, runtime: RuntimeEntry) => {
    if (!config || runtime.permission || runtime.userInput) return
    const session = queryClient.getQueryData<AgentSession>(daemonKeys.session(scopeKey, sessionId))
    if (session?.status === 'waiting' && session.turns.at(-1)?.status === 'running'
        && session.runtime_event_cursor?.runtime_id === runtime.runtimeId) {
      cacheSession({ ...session, status: 'working' })
    }
  }, [config, queryClient, cacheSession])

  const respond = useCallback(
    async (sessionId: string, requestId: string, optionId: string, observed?: PendingPermission) => {
      if (!client) throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      const runtime = entries.current.get(sessionId)
      if (!runtime) throw new Error(translate(localeRef.current, 'errors.no_live_runtime'))
      const permission = runtime.permission
      if (permission?.requestId !== requestId || (observed && observed !== permission)) return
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
    async (sessionId: string, requestId: string, answers: UserInputAnswer[], observed?: PendingUserInput) => {
      if (!client) throw new Error(translate(localeRef.current, 'errors.daemon_disconnected'))
      const runtime = entries.current.get(sessionId)
      if (!runtime) throw new Error(translate(localeRef.current, 'errors.no_live_runtime'))
      const userInput = runtime.userInput
      if (userInput?.requestId !== requestId || (observed && observed !== userInput)) return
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
      if (!client || phase !== 'connected' || !canStopBackgroundWork(item)) return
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
          controlId: item.controlId,
        }),
      }))
      try {
        await client.request(
          {
            type: 'stopBackgroundWork',
            key: item.key,
            controlId: item.controlId,
          },
          sessionId,
          runtime.runtimeId,
        )
      } catch (error) {
        if (entries.current.get(sessionId) !== runtime) return
        setBackgroundWork((current) => ({
          ...current,
          [sessionId]: reduceBackgroundWork(current[sessionId] ?? [], {
            type: 'stopFailed',
            key: item.key,
            controlId: item.controlId,
            message: errorMessage(error),
          }),
        }))
        toast.error(errorMessage(error))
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
          queryKey: daemonKeys.taskState(scopeKey),
        })
        return response.session
      } finally {
        responseForksInFlight.current.delete(session.id)
        setResponseForks((current) => removeRecordKey(current, session.id))
      }
    },
    [client, config, phase, queryClient, cacheSession],
  )

  // Poll daemon background work while any live process/subagent exists.
  const hasLiveBackgroundWork = useMemo(
    () =>
      Object.values(backgroundWork).some((items) => items.some((item) => isLiveBackgroundStatus(item.status))),
    [backgroundWork],
  )

  useEffect(() => {
    if (!client || phase !== 'connected' || !hasLiveBackgroundWork || client.daemonInfo?.capabilities.includes('daemonRuntime')) return
    const timer = window.setInterval(() => {
      for (const [sessionId, items] of Object.entries(liveWork.current)) {
        if (items.some((item) => isLiveBackgroundStatus(item.status))) {
          void refreshBackgroundWork(sessionId).catch(() => {})
        }
      }
    }, 5_000)
    return () => window.clearInterval(timer)
  }, [client, phase, hasLiveBackgroundWork, refreshBackgroundWork])

  useEffect(() => client?.service?.registerSaveGuard(() =>
    buckets.current.get(scopeKey)?.isSettled() ?? true
  ), [client, scopeKey])

  // If the daemon restarted (epoch changed) across a reconnect, drop stale
  // local runtime entries so the next attach/send starts fresh.
  useEffect(() => {
    if (!client || phase !== 'connected') return
    const bucket = buckets.current.getOrCreate(scopeKey, () => new WebRuntimeBucket())
    const epoch = client.serverEpoch
    if (epoch && bucket.lastEpoch && bucket.lastEpoch !== epoch) {
      bucket.resetForEpoch()
      setRuntimes({})
      setPermissions({})
      setUserInputs({})
      setBackgroundWork({})
    }
    if (epoch) bucket.lastEpoch = epoch
  }, [client, phase, connectionCount, scopeKey])

  useEffect(() => {
    const ownedKey = scopeKey
    buckets.current.getOrCreate(ownedKey, () => new WebRuntimeBucket())
    return () => {
      buckets.current.dispose(ownedKey, (bucket) => bucket.dispose())
    }
  }, [client, scopeKey])

  useEffect(() => () => {
    buckets.current.disposeAll((bucket) => bucket.dispose())
  }, [])

  const value = useMemo<RuntimeContextValue>(
    () => ({
      runtimes,
      restartingProviders,
      restartProvider,
      permissions,
      userInputs,
      backgroundWork,
      responseForks,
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
