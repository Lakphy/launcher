import { useQueryClient } from '@tanstack/react-query';
import {
  turnContext,
  bindComputerDraft,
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
  markBackgroundWorkLost,
  mergeLivePlanUsage,
  reduceBackgroundWork,
  restoredChallenges,
  type AgentSession,
  type BackgroundWorkEvent,
  type BackgroundWorkItem,
  type BackgroundWorkUpdate,
  type GoalOperation,
  type MessageAttachment,
  type PendingPermission,
  type PendingUserInput,
  type PlanUsage,
  type ProviderKind,
  type SequencedEvent,
  type UserInputAnswer,
} from '@launcher/client';
import { reduceRuntimeEvent } from '@launcher/client/event-reducer';
import { writeProviderProbeCache } from '@launcher/client/provider-probe-cache';
import * as Crypto from 'expo-crypto';
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from 'react';

import {
  attachDaemonSession,
  daemonKeys,
  hydrateSession,
  loadDaemonSettings,
  loadTaskState,
  materializeWorktree,
  persistSession,
  probeProvider,
  removeDaemonSession,
  type RuntimeAttachment,
  type TaskState,
} from './daemon-api';
import { persistentStorageSync } from './composer-preferences-store';
import { useDaemon } from './daemon-context';
import {
  applySessionOptions,
  beginTurn,
  createSession,
  providerPromptForSubmission,
  queueSubmission,
  sessionBusy,
  sessionCwd,
  sessionIsRunning,
  shouldApplyRuntimeEvent,
  submittedTurnIdentity,
  type NewSessionOptions,
  type SessionOptionChanges,
} from './mobile-runtime';
import {
  clearDaemonDisconnectErrors,
  isDaemonDisconnectError,
} from './runtime-errors';

export interface MobileRuntime {
  runtimeId: string;
  supportsSteer: boolean;
  starting: boolean;
  running: boolean;
}

interface RuntimeEntry extends MobileRuntime {
  optionsRevision?: number
  restartWhenIdle?: boolean
  awaitingText?: boolean
  permission?: PendingPermission;
  userInput?: PendingUserInput;
  restoreSubagents?: (events: readonly SequencedEvent[]) => void;
  /** Latest full projection, retained while subscribed even if the screen's
   * query is evicted. Never fall back to the snapshot captured on attach. */
  session: AgentSession;
  lastDriverError: string | null;
  unsubscribe: () => void;
  /** Buffered runtime events awaiting the next commit. */
  pending: SequencedEvent[];
  flushTimer: ReturnType<typeof setTimeout> | null;
  lastFlushAt: number;
}

interface PendingSubmission {
  providerPrompt: string;
  displayContent: string;
  attachments: MessageAttachment[];
}

/** Stream deltas commit at ≤ ~8.3 Hz, the desktop stream pump's cadence: the
 * transcript re-renders per commit, not per provider chunk. Interactive
 * events (permissions, turn lifecycle) flush the buffer immediately. */
const STREAM_COMMIT_MS = 120;

function deferrableEvent(event: SequencedEvent): boolean {
  const kind = event.event.kind;
  return kind === 'textDelta' || kind === 'reasoningDelta' || kind === 'usageUpdated' || kind === 'backgroundWork';
}

interface RuntimeContextValue {
  subagents: Record<string, BackgroundWorkItem[] | undefined>;
  stopSubagent: (sessionId: string, item: BackgroundWorkItem) => Promise<void>;
  runtimes: Record<string, MobileRuntime | undefined>;
  permissions: Record<string, PendingPermission | undefined>;
  userInputs: Record<string, PendingUserInput | undefined>;
  errors: Record<string, string | undefined>;
  attachSession: (session: AgentSession) => Promise<boolean>;
  sendPrompt: (
    session: AgentSession,
    prompt: string,
    attachments?: MessageAttachment[],
    providerPromptOverride?: string,
  ) => Promise<AgentSession>;
  steerPrompt: (
    session: AgentSession,
    prompt: string,
    attachments?: MessageAttachment[],
    providerPromptOverride?: string,
  ) => Promise<void>;
  createTask: (
    projectId: string,
    provider: ProviderKind,
    isolated: boolean,
    prompt: string,
    options?: NewSessionOptions,
    providerPromptOverride?: string,
    attachments?: MessageAttachment[],
  ) => Promise<AgentSession>;
  cancel: (sessionId: string, observedTurn?: string | null) => Promise<void>;
  respond: (sessionId: string, requestId: string, optionId: string, observed?: PendingPermission) => Promise<void>;
  respondUserInput: (
    sessionId: string,
    requestId: string,
    answers: UserInputAnswer[],
    observed?: PendingUserInput,
  ) => Promise<void>;
  updateSessionOptions: (sessionId: string, changes: SessionOptionChanges) => Promise<void>;
  sendGoalOperation: (session: AgentSession, operation: GoalOperation) => Promise<void>;
  renameSession: (sessionId: string, title: string) => Promise<void>;
  deleteSession: (sessionId: string) => Promise<void>;
  removeQueuedMessage: (sessionId: string, messageId: string) => Promise<void>;
  dismissError: (sessionId: string) => void;
}

const RuntimeContext = createContext<RuntimeContextValue | null>(null);
const clock = {
  nowSeconds: () => Math.floor(Date.now() / 1_000),
  nowMillis: () => Date.now(),
  randomUUID: Crypto.randomUUID,
};

class MobileRuntimeBucket {
  readonly entries = new Map<string, RuntimeEntry>();
  readonly attachRequests = new Map<string, Promise<boolean>>();
  /** The daemon connection count whose runtimes were last revalidated. */
  revalidatedConnections = 0;
  readonly persistTails = new Map<string, Promise<AgentSession>>();
  readonly persistTimers = new Map<string, ReturnType<typeof setTimeout>>();
  /** Advanced on every cache write of new local state, so a save reply that
   * lands after newer runtime events cannot roll the cache back to the
   * snapshot it saved. */
  readonly cacheGenerations = new Map<string, number>();
  readonly optionChanges = new SessionUpdates();
  readonly pendingSteers = new Map<string, PendingSubmission[]>();
  readonly drainingQueues = new Set<string>();

  dispose(): void {
    for (const entry of this.entries.values()) entry.unsubscribe();
    this.entries.clear();
    this.attachRequests.clear();
    this.persistTails.clear();
    this.cacheGenerations.clear();
    this.pendingSteers.clear();
    this.drainingQueues.clear();
    for (const timer of this.persistTimers.values()) clearTimeout(timer);
    this.persistTimers.clear();
    this.revalidatedConnections = 0;
  }
}

export function RuntimeProvider({ children }: { children: ReactNode }) {
  const daemon = useDaemon();
  const profileScopeKey = daemon.activeProfile?.id ?? 'disconnected';
  const queryClient = useQueryClient();
  const [runtimes, setRuntimes] = useState<Record<string, MobileRuntime | undefined>>({});
  const [subagents, setSubagents] = useState<RuntimeContextValue['subagents']>({});
  const [permissions, setPermissions] = useState<Record<string, PendingPermission | undefined>>({});
  const [userInputs, setUserInputs] = useState<Record<string, PendingUserInput | undefined>>({});
  const [errors, setErrors] = useState<Record<string, string | undefined>>({});
  const hasRecoveredDisconnectError = daemon.phase === 'connected'
    && Object.values(errors).some(isDaemonDisconnectError);
  const buckets = useRef(new ServerScopeMap<MobileRuntimeBucket>());
  const activeBucket = buckets.current.getOrCreate(profileScopeKey, () => new MobileRuntimeBucket());
  const activeBucketRef = useRef(activeBucket);
  activeBucketRef.current = activeBucket;
  const entries = useMemo(() => ({ get current() { return activeBucketRef.current.entries; } }), []);
  const attachRequests = useMemo(() => ({ get current() { return activeBucketRef.current.attachRequests; } }), []);
  const revalidatedConnections = useMemo(() => ({
    get current() { return activeBucketRef.current.revalidatedConnections; },
    set current(value: number) { activeBucketRef.current.revalidatedConnections = value; },
  }), []);
  const persistTails = useMemo(() => ({ get current() { return activeBucketRef.current.persistTails; } }), []);
  const persistTimers = useMemo(() => ({ get current() { return activeBucketRef.current.persistTimers; } }), []);
  const cacheGenerations = useMemo(() => ({ get current() { return activeBucketRef.current.cacheGenerations; } }), []);
  const optionChanges = useMemo(() => ({ get current() { return activeBucketRef.current.optionChanges; } }), []);
  const pendingSteers = useMemo(() => ({ get current() { return activeBucketRef.current.pendingSteers; } }), []);
  const drainingQueues = useMemo(() => ({ get current() { return activeBucketRef.current.drainingQueues; } }), []);
  const sendPromptRef = useRef<
    ((
      session: AgentSession,
      prompt: string,
      attachments?: MessageAttachment[],
      providerPromptOverride?: string,
      queuedMessageId?: string,
    ) => Promise<AgentSession>)
  >((...args) => sendPrompt(...args));

  /** Writes a session into the query cache without advancing its
   * generation: the daemon's echo of a snapshot this client already holds. */
  const writeSessionCache = useCallback((session: AgentSession) => {
    const profileId = daemon.activeProfile?.id;
    if (!profileId) return;
    const entry = entries.current.get(session.id);
    if (entry) entry.session = session;
    queryClient.setQueryData(daemonKeys.session(profileId, session.id), session);
    queryClient.setQueryData<TaskState>(daemonKeys.taskState(profileId), (current) => {
      if (!current) return current;
      const sessions = current.sessions.some((item) => item.id === session.id)
        ? current.sessions.map((item) => item.id === session.id ? session : item)
        : [...current.sessions, session];
      return { ...current, sessions };
    });
  }, [daemon.activeProfile?.id, queryClient]);

  /** Caches new local state — a submission, a runtime event, an edit. */
  const cacheSession = useCallback((session: AgentSession) => {
    cacheGenerations.current.set(
      session.id,
      (cacheGenerations.current.get(session.id) ?? 0) + 1,
    );
    const entry = entries.current.get(session.id);
    const running = sessionIsRunning(session);
    if (entry && entry.running !== running) {
      entry.running = running;
      setRuntimes((current) => ({ ...current, [session.id]: publicRuntime(entry) }));
    }
    writeSessionCache(session);
  }, [writeSessionCache]);

  /** Full session from the query cache, hydrating from the daemon when only
   * the list skeleton is known. A skeleton must never be persisted back — it
   * would blank the stored transcript. */
  const loadFullSession = useCallback(async (sessionId: string): Promise<AgentSession> => {
    const client = daemon.client;
    const profileId = daemon.activeProfile?.id;
    if (!client || !profileId) throw new Error('launcher-daemon is disconnected');
    const cached = queryClient.getQueryData<AgentSession>(
      daemonKeys.session(profileId, sessionId),
    ) ?? entries.current.get(sessionId)?.session;
    if (cached) return cached;
    // Share the screen's in-flight hydration. An independent fetch could
    // finish after subscription and overwrite events already applied live.
    const hydrated = await queryClient.fetchQuery({
      queryKey: daemonKeys.session(profileId, sessionId),
      queryFn: () => hydrateSession(client, sessionId),
    });
    if (!hydrated) throw new Error('This task no longer exists on the daemon');
    return hydrated;
  }, [daemon.activeProfile?.id, daemon.client, queryClient]);

  const persistOrdered = useCallback((session: AgentSession): Promise<AgentSession> => {
    const client = daemon.client;
    const profileId = daemon.activeProfile?.id;
    if (!client || !profileId) return Promise.reject(new Error('launcher-daemon is disconnected'));
    const clientGeneration = client.generation;
    const generation = cacheGenerations.current.get(session.id);
    const previous = persistTails.current.get(session.id);
    const operation = (previous ?? Promise.resolve(session))
      .catch(() => session)
      .then(() => persistSession(client, session))
      .then((saved) => {
        // A late save must never replace newer runtime events or cross a reconnect.
        if (
          client.generation === clientGeneration &&
          cacheGenerations.current.get(session.id) === generation
        ) {
          writeSessionCache(saved);
        }
        return saved;
      });
    persistTails.current.set(session.id, operation);
    void operation.finally(() => {
      if (persistTails.current.get(session.id) === operation) persistTails.current.delete(session.id);
    }).catch(() => {});
    return operation;
  }, [daemon.activeProfile?.id, daemon.client, writeSessionCache]);

  const schedulePersist = useCallback((sessionId: string) => {
    const profileId = daemon.activeProfile?.id;
    if (!profileId) return;
    const previous = persistTimers.current.get(sessionId);
    if (previous) clearTimeout(previous);
    const timer = setTimeout(() => {
      persistTimers.current.delete(sessionId);
      const latest = queryClient.getQueryData<AgentSession>(
        daemonKeys.session(profileId, sessionId),
      );
      if (latest) void persistOrdered(latest).catch((cause) => {
        setErrors((current) => ({ ...current, [sessionId]: errorMessage(cause) }));
      });
    }, 500);
    persistTimers.current.set(sessionId, timer);
  }, [daemon.activeProfile?.id, persistOrdered, queryClient]);

  const removeRuntime = useCallback((sessionId: string) => {
    const entry = entries.current.get(sessionId);
    entry?.unsubscribe();
    entries.current.delete(sessionId);
    setSubagents((current) => current[sessionId]
      ? { ...current, [sessionId]: markBackgroundWorkLost(current[sessionId]) }
      : current);
    setPermissions((values) => removeKey(values, sessionId));
    setUserInputs((values) => removeKey(values, sessionId));
    pendingSteers.current.delete(sessionId);
    setRuntimes((current) => removeKey(current, sessionId));
  }, []);

  /** After a settled turn is persisted, submit the oldest queued message as
   * the next turn. Guarded per session so one settle drains one message. */
  const drainQueue = useCallback(async (sessionId: string) => {
    const profileId = daemon.activeProfile?.id;
    if (!profileId || drainingQueues.current.has(sessionId)) return;
    const latest = queryClient.getQueryData<AgentSession>(
      daemonKeys.session(profileId, sessionId),
    );
    if (!latest || latest.status !== 'idle') return;
    const next = latest.queued_messages?.[0];
    if (!next) return;
    drainingQueues.current.add(sessionId);
    try {
      // Persist the queue removal and the submitted message together.
      await sendPromptRef.current(
        latest,
        next.display_content ?? next.content,
        next.attachments ?? [],
        next.content,
        next.id,
      );
    } catch (cause) {
      setErrors((values) => ({ ...values, [sessionId]: errorMessage(cause) }));
    } finally {
      drainingQueues.current.delete(sessionId);
    }
  }, [daemon.activeProfile?.id, queryClient]);

  const subscribe = useCallback(function subscribe(
    session: AgentSession,
    runtimeId: string,
    attachment?: RuntimeAttachment,
  ): RuntimeEntry {
    const client = daemon.client;
    const profileId = daemon.activeProfile?.id;
    if (!client || !profileId) throw new Error('launcher-daemon is disconnected');
    const existing = entries.current.get(session.id);
    if (existing) return existing;

    const entry: RuntimeEntry = {
      session,
      runtimeId,
      supportsSteer: attachment?.supportsSteer ?? false,
      starting: !attachment,
      running: sessionIsRunning(session),
      lastDriverError: null,
      unsubscribe: () => {},
      pending: [],
      flushTimer: null,
      lastFlushAt: 0,
    };
    entries.current.set(session.id, entry);
    // Keep the live requests in sync before React commits. A reply can race
    // the next prompt, and restoring the same question must preserve its form.
    const applyChallenges = (permission?: PendingPermission | null, userInput?: PendingUserInput | null) => {
      if (permission !== undefined && entry.permission?.requestId !== permission?.requestId) {
        entry.permission = permission ?? undefined;
        setPermissions((values) => ({ ...values, [session.id]: permission ?? undefined }));
      }
      if (userInput !== undefined && entry.userInput?.requestId !== userInput?.requestId) {
        entry.userInput = userInput ?? undefined;
        setUserInputs((values) => ({ ...values, [session.id]: userInput ?? undefined }));
      }
    };
    let replayChallenges = true;
    const workReplay = createBackgroundWorkReplay(session.id, runtimeId, true);
    entry.restoreSubagents = (events) => {
      const items = workReplay.restore(events);
      if (!items) return;
      setSubagents((values) => {
        if (!items.length && !values[session.id]?.length) return values;
        return { ...values, [session.id]: restoreSubagents(values[session.id] ?? [], items) };
      });
    };
    const restore = (snapshot: AgentSession, attached: RuntimeAttachment) => {
      if (entries.current.get(session.id) !== entry) return;
      replayChallenges = attached.pendingChallenges === undefined;
      if (attached.subagents) entry.restoreSubagents?.(attached.subagents);
      if (attached.pendingChallenges || snapshot.turns.at(-1)?.status !== 'running') {
        const { permission, userInput } = restoredChallenges(snapshot, runtimeId, attached.pendingChallenges ?? []);
        applyChallenges(permission ?? null, userInput ?? null);
      }
    };
    if (attachment) restore(session, attachment);
    cacheSession(session);
    setRuntimes((current) => ({ ...current, [session.id]: publicRuntime(entry) }));

    /** Apply one (possibly coalesced) event to `current` and collect its
     * side effects; the caller commits once per flush. */
    interface FlushState {
      current: AgentSession;
      work: BackgroundWorkUpdate[];
      mutated: boolean;
      settled: boolean;
      removeRuntime: boolean;
    }
    const reduceOne = (state: FlushState, event: SequencedEvent) => {
      if (event.event.kind === 'backgroundWork') {
        // Only the cursor is part of the transcript projection.
        state.current = { ...state.current, runtime_event_cursor: {
          runtime_id: event.runtimeId, epoch: event.epoch, sequence: event.sequence,
        } };
        state.mutated = true;
        return;
      }
      if (event.event.kind === 'connected' || event.event.kind === 'turnStarted' || event.event.kind === 'turnFinished') {
        entry.lastDriverError = null;
      } else if (event.event.kind === 'error' && typeof event.event.payload === 'string') {
        entry.lastDriverError = event.event.payload;
      }
      if (event.event.kind === 'steerAccepted') {
        const payload = event.event.payload as { message?: string };
        // The provider folded a steer into the live turn. Ours is pending
        // here; another client's is not, and its message belongs in this
        // transcript just the same — the desktop mirrors it too.
        const pending = pendingSteers.current.get(session.id)?.shift();
        const content = payload.message ?? pending?.providerPrompt;
        if (content) {
          state.current = {
            ...state.current,
            messages: [
              ...state.current.messages,
              {
                id: clock.randomUUID(),
                turn_id: state.current.turns.at(-1)?.id ?? null,
                role: 'user',
                content,
                display_content: pending && (
                  pending.attachments.length || pending.providerPrompt !== pending.displayContent
                ) ? pending.displayContent : null,
                attachments: pending?.attachments ?? [],
                created_at: clock.nowSeconds(),
                streaming: false,
              },
            ],
          };
        }
      } else if (event.event.kind === 'steerRejected') {
        const pending = pendingSteers.current.get(session.id)?.shift();
        if (pending) {
          state.current = queueSubmission(
            state.current,
            pending.displayContent,
            clock,
            pending.attachments,
            pending.providerPrompt,
          );
          void persistOrdered(state.current).catch(() => {});
          setErrors((values) => ({
            ...values,
            [session.id]: 'The agent couldn’t take that mid-turn, so it was queued for the next turn.',
          }));
        }
      }
      if (event.event.kind === 'planUsageUpdated' && event.event.payload) {
        const incoming = event.event.payload as PlanUsage;
        queryClient.setQueryData<PlanUsage | null>(
          daemonKeys.planUsage(profileId, state.current.provider),
          (previous) => mergeLivePlanUsage(previous, incoming),
        );
      }
      const result = reduceRuntimeEvent(state.current, event, clock, entry.lastDriverError);
      state.current = result.session;
      state.mutated = true;
      if (event.event.kind === 'requestResolved') {
          const id = (event.event.payload as {requestId: string}).requestId
          if (entry.permission?.requestId === id) result.permission = null
          if (entry.userInput?.requestId === id) result.userInput = null
        }
      applyChallenges(result.permission, result.userInput);
      if (result.error) setErrors((values) => ({ ...values, [session.id]: result.error }));
      if (result.settled || result.queueReady) state.settled = true;
      if (result.removeRuntime) state.removeRuntime = true;
    };

    /** Drain the buffer as one commit. Adjacent same-kind stream deltas
     * coalesce into a single reduce (the desktop's `pop_stream_batch`), with
     * per-event dedupe gates so a replay straddling the cursor stays exact. */
    const flush = () => {
      entry.flushTimer = null;
      entry.lastFlushAt = Date.now();
      if (entries.current.get(session.id) !== entry) {
        entry.pending.length = 0;
        return;
      }
      const batch = entry.pending.splice(0);
      if (!batch.length) return;
      const key = daemonKeys.session(profileId, session.id);
      const state: FlushState = {
        current: queryClient.getQueryData<AgentSession>(key) ?? entry.session,
        work: [],
        mutated: false,
        settled: false,
        removeRuntime: false,
      };
      let run: { kind: 'textDelta' | 'reasoningDelta'; text: string; envelope: SequencedEvent } | null = null;
      const flushRun = () => {
        if (!run) return;
        reduceOne(state, { ...run.envelope, event: { kind: run.kind, payload: run.text } });
        run = null;
      };
      for (const event of batch) {
        if (client.serverEpoch && event.epoch !== client.serverEpoch) continue;
        const work = workReplay.read(event);
        if (work) state.work.push(work);
        if (!shouldApplyRuntimeEvent(state.current, event, replayChallenges)) {
          if (event.event.kind === 'processExited') state.removeRuntime = true;
          continue;
        }
        const kind = event.event.kind;
        if ((kind === 'textDelta' || kind === 'reasoningDelta') && typeof event.event.payload === 'string') {
          if (run && run.kind === kind) {
            run.text += event.event.payload;
            run.envelope = event;
          } else {
            flushRun();
            run = { kind, text: event.event.payload, envelope: event };
          }
          continue;
        }
        flushRun();
        reduceOne(state, event);
      }
      flushRun();
      if (state.work.length) {
        setSubagents((current) => {
          const items = state.work.reduce(reduceBackgroundWork, current[session.id] ?? []);
          if (!items.length) return current;
          return { ...current, [session.id]: items };
        });
      }
      if (!state.mutated) {
        if (state.removeRuntime) removeRuntime(session.id);
        return;
      }
      cacheSession(state.current);
      if (state.settled) {
        const timer = persistTimers.current.get(session.id);
        if (timer) clearTimeout(timer);
        persistTimers.current.delete(session.id);
        const managed = client.daemonInfo?.capabilities.includes('daemonRuntime');
        void (managed ? Promise.resolve() : persistOrdered(state.current))
          .then(() => queryClient.invalidateQueries({ queryKey: daemonKeys.taskState(profileId) }))
          .then(() => managed ? undefined : drainQueue(session.id))
          .catch((cause) => {
            setErrors((values) => ({ ...values, [session.id]: errorMessage(cause) }));
          });
      } else {
        if (!client.daemonInfo?.capabilities.includes('providerReceipts')) schedulePersist(session.id);
      }
      if (state.removeRuntime) removeRuntime(session.id);
    };

    const unsubscribe = client.subscribe(session.id, runtimeId, (event) => {
      if (event.event.kind === 'computerUseUpdated') return;
      if (entries.current.get(session.id) !== entry) return;
      entry.pending.push(event);
      if (event.event.kind === 'turnStarted') entry.awaitingText = true;
      const firstText = entry.awaitingText && event.event.kind === 'textDelta' && Boolean(event.event.payload);
      if (firstText) entry.awaitingText = false;
      if (firstText || !deferrableEvent(event)) {
        if (entry.flushTimer) {
          clearTimeout(entry.flushTimer);
          entry.flushTimer = null;
        }
        flush();
        return;
      }
      if (entry.flushTimer) return;
      const wait = Math.max(0, STREAM_COMMIT_MS - (Date.now() - entry.lastFlushAt));
      entry.flushTimer = setTimeout(flush, wait);
    }, (snapshot, attached) => {
      if (entries.current.get(session.id) !== entry) return;
      cacheSession(snapshot);
      if (attached.runtimeId !== runtimeId) {
        removeRuntime(session.id);
        if (attached.runtimeId) {
          subscribe(snapshot, attached.runtimeId, attached);
        }
      } else {
        restore(snapshot, attached);
      }
    });
    const teardown = () => {
      if (entry.flushTimer) {
        clearTimeout(entry.flushTimer);
        entry.flushTimer = null;
      }
      entry.pending.length = 0;
      unsubscribe();
    };
    if (entries.current.get(session.id) === entry) entry.unsubscribe = teardown;
    else teardown();
    return entry;
  }, [cacheSession, daemon.activeProfile?.id, daemon.client, drainQueue, persistOrdered, queryClient, removeRuntime, schedulePersist]);

  const attachSession = useCallback((session: AgentSession): Promise<boolean> => {
    const client = daemon.client;
    const profileId = daemon.activeProfile?.id;
    if (!client || !profileId || daemon.phase !== 'connected') return Promise.resolve(false);
    if (entries.current.has(session.id)) return Promise.resolve(true);
    const pending = attachRequests.current.get(session.id);
    if (pending) return pending;

    const request = (async () => {
      // The screen may still be displaying a list placeholder. Its empty
      // arrays are not a transcript, so hydrate before replaying any events.
      const hydrated = await loadFullSession(session.id);
      const attached = await attachDaemonSession(client, session.id);
      if (!client.connected || !attached) return false;
      const live = await readLiveOptions(client, session.id, attached.runtimeId);
      if (!client.connected || entries.current.has(session.id)) return entries.current.has(session.id);
      let current = queryClient.getQueryData<AgentSession>(
        daemonKeys.session(profileId, session.id),
      ) ?? hydrated;
      if (live && !live.restartRequired) {
        current = { ...current, ...live.fields };
        cacheSession(current);
      }
      const entry = subscribe(current, attached.runtimeId, attached);
      entry.optionsRevision = live?.revision;
      entry.restartWhenIdle = live?.restartRequired;
      return true;
    })().finally(() => {
      if (attachRequests.current.get(session.id) === request) attachRequests.current.delete(session.id);
    });
    attachRequests.current.set(session.id, request);
    return request;
  }, [cacheSession, daemon.activeProfile?.id, daemon.client, daemon.phase, loadFullSession, queryClient, subscribe]);

  const sendPrompt = useCallback(async (
    inputSession: AgentSession,
    rawPrompt: string,
    attachments: MessageAttachment[] = [],
    providerPromptOverride?: string,
    queuedMessageId?: string,
  ): Promise<AgentSession> => {
    const client = daemon.client;
    const profileId = daemon.activeProfile?.id;
    if (!client || !profileId || daemon.phase !== 'connected') {
      throw new Error('launcher-daemon is disconnected');
    }
    const prompt = attachments.some((a) => a.tag) ? rawPrompt : rawPrompt.trim();
    if (!prompt && attachments.length === 0) return inputSession;
    const providerPrompt = providerPromptOverride === undefined
      ? providerPromptForSubmission(prompt, attachments)
      : attachments.some((a) => a.tag) ? providerPromptOverride : providerPromptOverride.trim();
    // The screen can hand over a task-list skeleton while hydration is
    // still in flight; building the turn on that would persist a transcript
    // with only the new messages. Always start from the full session.
    await optionChanges.current.ready(inputSession.id);
    let current = await loadFullSession(inputSession.id);
    if (queuedMessageId && (sessionBusy(current) || current.queued_messages?.[0]?.id !== queuedMessageId)) {
      return current;
    }
    if (sessionBusy(current)) {
      const queued = queueSubmission(current, prompt, clock, attachments, providerPrompt);
      cacheSession(queued);
      return persistOrdered(queued);
    }

    if (!entries.current.has(current.id)) await attachSession(current);
    let runtime = entries.current.get(current.id);
    const managed = client.daemonInfo?.capabilities.includes('daemonRuntime');
    const expectedRuntimeId = runtime?.restartWhenIdle ? runtime.runtimeId : undefined;
    if (runtime?.restartWhenIdle) {
      if (!managed) await client.request({ type: 'closeSession' }, current.id, runtime.runtimeId);
      if (entries.current.get(current.id) !== runtime) throw new Error('Runtime changed during restart');
      removeRuntime(current.id);
      runtime = undefined;
    }
    let startup: { binary: string; cwd: string } | null = null;
    if (!runtime) {
      const state = await loadTaskState(client);
      const project = state.projects.find((item) => item.id === current.project_id);
      if (!project) throw new Error('This task’s project is no longer available on the daemon');
      if (current.workspace?.kind === 'newWorktree') {
        current = await materializeWorktree(
          client,
          current,
          project.path,
          prompt || attachments[0]?.name || 'task',
        );
        cacheSession(current);
        current = await persistOrdered(current);
      }
      if (managed) {
        startup = { binary: '', cwd: sessionCwd(current, project) };
      } else {
        const settings = await loadDaemonSettings(client);
        const probe = await probeProvider(client, current.provider, settings);
        if (!probe.installed || !probe.path) {
          throw new Error(`${current.provider} is not installed on the daemon host`);
        }
        if (daemon.activeProfile) {
          writeProviderProbeCache(
            persistentStorageSync(),
            daemon.activeProfile.id,
            current.provider,
            settings.provider_binary_overrides?.[current.provider] ?? null,
            probe,
          );
        }
        startup = { binary: probe.path, cwd: sessionCwd(current, project) };
      }
    }

    current = beginTurn(current, prompt, clock, attachments, providerPrompt, queuedMessageId);
    // The ids beginTurn gave the turn and its user message ride along with
    // the prompt, so every other client attached to the runtime mirrors the
    // same rows instead of minting its own.
    const submitted = submittedTurnIdentity(current);
    cacheSession(current);
    if (!client.daemonInfo?.capabilities.includes('daemonRuntime') &&
      (!runtime || !client.daemonInfo?.capabilities.includes('providerReceipts'))) {
      current = await persistOrdered(current);
    }
    try {
      if (!runtime) {
        const runtimeId = Crypto.randomUUID();
        runtime = subscribe(current, runtimeId);
        const response = await client.request({
          ...(client.daemonInfo?.capabilities.includes('daemonRuntime')
            ? { type: 'startTask' as const, projectId: current.project_id, expectedRuntimeId }
            : { type: 'start' as const }),
          options: {
            provider: current.provider,
            binary: startup!.binary,
            cwd: startup!.cwd,
            mode: current.runtime_mode,
            model: current.model ?? null,
            reasoningEffort: current.reasoning_effort ?? null,
            serviceTier: current.service_tier ?? null,
            contextWindow: current.context_window ?? null,
            agentPreset: current.agent_preset ?? null,
            computerUseEnabled: typeof __DEV__ !== 'undefined' && __DEV__ && startComputerTask(client, current.provider, current.id),
            providerCursor: client.daemonInfo?.capabilities.includes('daemonRuntime') ? null : current.provider_cursor as never,
          },
        }, current.id, runtimeId);
        if (response.type === 'sessionRuntime' && response.runtimeId) {
          runtime.unsubscribe();
          runtime = subscribe(current, response.runtimeId, { ...response, runtimeId: response.runtimeId });
        } else if (response.type !== 'started') {
          throw new Error(`Expected daemon response started, received ${response.type}`);
        }
        runtime.supportsSteer = response.supportsSteer;
        runtime.starting = false;
        setRuntimes((values) => ({ ...values, [current.id]: publicRuntime(runtime!) }));
      }
      await client.request(
        {
          type: 'prompt',
          prompt: providerPrompt,
          ...(client.daemonInfo?.capabilities.includes('providerReceipts')
            ? { context: { ...turnContext(current, prompt, attachments), revision: runtime.optionsRevision } } : {}),
          turnId: submitted.turnId,
          messageId: submitted.messageId,
        },
        current.id,
        runtime.runtimeId,
      );
      setErrors((values) => removeKey(values, current.id));
      return current;
    } catch (cause) {
      if (runtime?.starting) removeRuntime(current.id);
      if (!client.connected || client.daemonInfo?.capabilities.includes('sessionHeads')) {
        client.reconcileSession(current.id);
        throw cause;
      }
      const latest = queryClient.getQueryData<AgentSession>(
        daemonKeys.session(profileId, current.id),
      ) ?? current;
      const cursor = latest.runtime_event_cursor;
      const failed = reduceRuntimeEvent(latest, {
        sessionId: latest.id,
        runtimeId: runtime?.runtimeId ?? Crypto.randomUUID(),
        epoch: cursor?.epoch ?? `mobile-${Date.now()}`,
        sequence: (cursor?.sequence ?? 0) + 1,
        event: { kind: 'turnFinished', payload: { success: false, summary: errorMessage(cause) } },
      }, clock).session;
      cacheSession(failed);
      await persistOrdered(failed).catch(() => failed);
      throw cause;
    }
  }, [attachSession, cacheSession, daemon.activeProfile?.id, daemon.client, daemon.phase, loadFullSession, persistOrdered, queryClient, removeRuntime, subscribe]);

  useEffect(() => {
    sendPromptRef.current = sendPrompt;
  }, [sendPrompt]);

  /** Inject a prompt into the running turn when the provider supports it;
   * otherwise fall through to sendPrompt, which queues while busy. */
  const steerPrompt = useCallback(async (
    session: AgentSession,
    rawPrompt: string,
    attachments: MessageAttachment[] = [],
    providerPromptOverride?: string,
  ) => {
    const client = daemon.client;
    const prompt = attachments.some((a) => a.tag) ? rawPrompt : rawPrompt.trim();
    if (!prompt && attachments.length === 0) return;
    const providerPrompt = providerPromptOverride === undefined
      ? providerPromptForSubmission(prompt, attachments)
      : attachments.some((a) => a.tag) ? providerPromptOverride : providerPromptOverride.trim();
    if (!client || daemon.phase !== 'connected') throw new Error('launcher-daemon is disconnected');
    await optionChanges.current.ready(session.id);
    const runtime = entries.current.get(session.id);
    if (
      !runtime || runtime.restartWhenIdle || !runtime.supportsSteer ||
      session.status === 'connecting' || session.status === 'idle' || session.status === 'failed'
    ) {
      await sendPrompt(session, prompt, attachments, providerPrompt);
      return;
    }
    if (client.daemonInfo?.capabilities.includes('providerReceipts')) {
      const turnId = session.turns.at(-1)?.id
      if (!turnId) throw new Error('The active turn has ended')
      await client.request({
        type: 'steer', prompt: providerPrompt, turnId,
        context: { ...turnContext(await loadFullSession(session.id), '', []), revision: runtime.optionsRevision },
        submission: {
          id: Crypto.randomUUID(), content: providerPrompt,
          display_content: prompt, attachments, created_at: Math.floor(Date.now() / 1000),
        },
      }, session.id, runtime.runtimeId)
      return
    }
    const pending = pendingSteers.current.get(session.id) ?? [];
    pending.push({ providerPrompt, displayContent: prompt, attachments });
    pendingSteers.current.set(session.id, pending);
    await client.request({ type: 'steer', prompt: providerPrompt }, session.id, runtime.runtimeId);
  }, [daemon.client, daemon.phase, loadFullSession, sendPrompt]);

  const createTask = useCallback(async (
    projectId: string,
    provider: ProviderKind,
    isolated: boolean,
    prompt: string,
    options: NewSessionOptions = {},
    providerPromptOverride?: string,
    attachments: MessageAttachment[] = [],
  ): Promise<AgentSession> => {
    const profileId = daemon.activeProfile?.id;
    if (!profileId || !daemon.client || daemon.phase !== 'connected') {
      throw new Error('launcher-daemon is disconnected');
    }
    const draft = createSession(projectId, provider, isolated, clock, options);
    cacheSession(draft);
    const saved = await persistOrdered(draft);
    if (typeof __DEV__ !== 'undefined' && __DEV__ && options.computerDraft && saved.id === draft.id) {
      bindComputerDraft(daemon.client, options.computerDraft, saved.id);
    }
    try {
      return await sendPrompt(saved, prompt, attachments, providerPromptOverride);
    } catch (cause) {
      setErrors((values) => ({ ...values, [saved.id]: errorMessage(cause) }));
      return queryClient.getQueryData<AgentSession>(
        daemonKeys.session(profileId, saved.id),
      ) ?? saved;
    }
  }, [cacheSession, daemon.activeProfile?.id, daemon.client, daemon.phase, persistOrdered, queryClient, sendPrompt]);

  /** Local /goal commands use the native provider operation without adding
   * a user prompt. A fresh task still needs a subscribed provider runtime;
   * its goalUpdated/turnStarted events supply the authoritative state. */
  const sendGoalOperation = useCallback(async (inputSession: AgentSession, operation: GoalOperation) => {
    const client = daemon.client;
    if (!client || daemon.phase !== 'connected') throw new Error('launcher-daemon is disconnected');
    let current = await loadFullSession(inputSession.id);
    if (current.provider !== 'codex') throw new Error('Goals require Codex');
    if (!entries.current.has(current.id)) await attachSession(current);
    let runtime = entries.current.get(current.id);
    if (!runtime) {
      const state = await loadTaskState(client);
      const project = state.projects.find((item) => item.id === current.project_id);
      if (!project) throw new Error('This task’s project is no longer available on the daemon');
      let binary = '';
      if (!client.daemonInfo?.capabilities.includes('daemonRuntime')) {
        const probe = await probeProvider(client, current.provider, await loadDaemonSettings(client));
        if (!probe.installed || !probe.path) throw new Error('Codex is not installed on the daemon host');
        binary = probe.path;
      }
      current = await materializeWorktree(
        client, current, project.path,
        operation.kind === 'set' ? operation.objective || 'goal' : 'goal',
      );
      cacheSession(current);
      current = await persistOrdered(current);
      const runtimeId = Crypto.randomUUID();
      runtime = subscribe(current, runtimeId);
      try {
        const response = await client.request({
          ...(client.daemonInfo?.capabilities.includes('daemonRuntime')
            ? { type: 'startTask' as const, projectId: current.project_id }
            : { type: 'start' as const }),
          options: {
            provider: current.provider,
            binary,
            cwd: sessionCwd(current, project),
            mode: current.runtime_mode,
            model: current.model ?? null,
            reasoningEffort: current.reasoning_effort ?? null,
            serviceTier: current.service_tier ?? null,
            contextWindow: current.context_window ?? null,
            agentPreset: current.agent_preset ?? null,
            computerUseEnabled: typeof __DEV__ !== 'undefined' && __DEV__ && startComputerTask(client, current.provider, current.id),
            providerCursor: client.daemonInfo?.capabilities.includes('daemonRuntime') ? null : current.provider_cursor as never,
          },
        }, current.id, runtimeId);
        if (response.type === 'sessionRuntime' && response.runtimeId) {
          runtime.unsubscribe();
          runtime = subscribe(current, response.runtimeId, { ...response, runtimeId: response.runtimeId });
        } else if (response.type !== 'started') throw new Error('The daemon could not start Codex');
        runtime.supportsSteer = response.supportsSteer;
        runtime.starting = false;
        setRuntimes((values) => ({ ...values, [current.id]: publicRuntime(runtime!) }));
      } catch (cause) {
        removeRuntime(current.id);
        throw cause;
      }
    }
    await client.request({ type: 'goal', operation }, current.id, runtime.runtimeId);
  }, [attachSession, cacheSession, daemon.client, daemon.phase, loadFullSession, persistOrdered, removeRuntime, subscribe]);

  const stopSubagent = useCallback(async (sessionId: string, item: BackgroundWorkItem) => {
    const client = daemon.client;
    const runtime = entries.current.get(sessionId);
    if (item.key.kind !== 'subagent' || !canStopBackgroundWork(item)) return;
    if (!client || !runtime || daemon.phase !== 'connected') throw new Error('Task is disconnected');
    const update = (event: BackgroundWorkEvent) => {
      if (entries.current.get(sessionId) !== runtime) return;
      setSubagents((current) => ({
        ...current, [sessionId]: reduceBackgroundWork(current[sessionId] ?? [], event),
      }));
    };
    update({ type: 'stopRequested', key: item.key, controlId: item.controlId });
    try {
      await client.request({
        type: 'stopBackgroundWork', key: item.key, controlId: item.controlId,
      }, sessionId, runtime.runtimeId);
    } catch (cause) {
      update({ type: 'stopFailed', key: item.key, controlId: item.controlId, message: errorMessage(cause) });
      throw cause;
    }
  }, [daemon.client, daemon.phase]);

  const cancel = useCallback(async (sessionId: string, observedTurn?: string | null) => {
    const client = daemon.client;
    if (!client) throw new Error('launcher-daemon is disconnected');
    const runtime = entries.current.get(sessionId);
    if (!runtime) throw new Error('This task has no live agent runtime');
    if (client.daemonInfo?.capabilities.includes('daemonRuntime')) {
      const profileId = daemon.activeProfile?.id;
      const session = profileId ? queryClient.getQueryData<AgentSession>(daemonKeys.session(profileId, sessionId)) : undefined;
      const turn = session?.turns.at(-1);
      if (turn?.status === 'running' && (observedTurn === undefined || turn.id === observedTurn)) {
        await client.request({ type: 'cancelTurn', turnId: turn.id }, sessionId, runtime.runtimeId);
      }
      return;
    }
    await client.request({ type: 'cancel' }, sessionId, runtime.runtimeId);
  }, [daemon.client, daemon.activeProfile?.id, queryClient]);

  const markWorking = useCallback((sessionId: string, runtime: RuntimeEntry) => {
    const profileId = daemon.activeProfile?.id;
    if (!profileId || runtime.permission || runtime.userInput) return;
    const key = daemonKeys.session(profileId, sessionId);
    const session = queryClient.getQueryData<AgentSession>(key) ?? runtime.session;
    if (session.status !== 'waiting' || session.turns.at(-1)?.status !== 'running'
      || session.runtime_event_cursor?.runtime_id !== runtime.runtimeId) return;
    const updated = { ...session, status: 'working' as const };
    cacheSession(updated);
    if (daemon.client?.daemonInfo?.capabilities.includes('daemonRuntime')) return;
    void persistOrdered(updated).catch((cause) => {
      setErrors((values) => ({ ...values, [sessionId]: errorMessage(cause) }));
    });
  }, [cacheSession, daemon.activeProfile?.id, daemon.client, persistOrdered, queryClient]);

  const respond = useCallback(async (sessionId: string, requestId: string, optionId: string, observed?: PendingPermission) => {
    const client = daemon.client;
    const runtime = entries.current.get(sessionId);
    if (!client || !runtime) throw new Error('This task has no live agent runtime');
    const permission = runtime.permission;
    if (permission?.requestId !== requestId || (observed && observed !== permission)) return;
    await client.request({ type: 'respond', requestId, optionId }, sessionId, runtime.runtimeId);
    if (entries.current.get(sessionId) !== runtime || permission?.requestId !== requestId || runtime.permission !== permission) return;
    runtime.permission = undefined;
    setPermissions((values) => removeKey(values, sessionId));
    markWorking(sessionId, runtime);
  }, [daemon.client, markWorking]);

  const respondUserInput = useCallback(async (
    sessionId: string,
    requestId: string,
    answers: UserInputAnswer[],
    observed?: PendingUserInput,
  ) => {
    const client = daemon.client;
    const runtime = entries.current.get(sessionId);
    if (!client || !runtime) throw new Error('This task has no live agent runtime');
    const userInput = runtime.userInput;
    if (userInput?.requestId !== requestId || (observed && observed !== userInput)) return;
    await client.request(
      { type: 'respondUserInput', requestId, answers },
      sessionId,
      runtime.runtimeId,
    );
    if (entries.current.get(sessionId) !== runtime || userInput?.requestId !== requestId || runtime.userInput !== userInput) return;
    runtime.userInput = undefined;
    setUserInputs((values) => removeKey(values, sessionId));
    markWorking(sessionId, runtime);
  }, [daemon.client, markWorking]);

  /** Change model traits / access mode. Applied live via
   * applyOptions when a runtime exists; a runtime that can't take the change
   * is closed so the next prompt restarts with the new options. */
  const updateSessionOptions = useCallback(async (
    sessionId: string,
    changes: SessionOptionChanges,
  ) => optionChanges.current.run(sessionId, async () => {
    const client = daemon.client;
    const profileId = daemon.activeProfile?.id;
    if (!client || !profileId || daemon.phase !== 'connected') {
      throw new Error('launcher-daemon is disconnected');
    }
    const current = await loadFullSession(sessionId);
    const next = applySessionOptions(current, changes, clock);
    cacheSession(next);
    const runtime = entries.current.get(sessionId);
    let applied = false;
    try {
      if (runtime && !runtime.starting && !runtime.restartWhenIdle && liveOptionsChanged(current, next)) {
        const response = await client.request({
          type: 'applyOptions',
          options: liveOptions(next),
        }, sessionId, runtime.runtimeId);
        if (response.type === 'optionsApplied') runtime.optionsRevision = response.revision;
        applied = response.type === 'optionsApplied' && response.applied;
        if (!applied && entries.current.get(sessionId) === runtime) {
          if (client.daemonInfo?.capabilities.includes('daemonRuntime') || sessionBusy(await loadFullSession(sessionId))) runtime.restartWhenIdle = true;
          else {
            await client.request({ type: 'closeSession' }, sessionId, runtime.runtimeId);
            removeRuntime(sessionId);
          }
        }
      }
      await persistOrdered(queryClient.getQueryData<AgentSession>(daemonKeys.session(profileId, sessionId)) ?? next);
    } catch (cause) {
      const latest = queryClient.getQueryData<AgentSession>(daemonKeys.session(profileId, sessionId));
      if (applied && runtime) runtime.restartWhenIdle = true;
      else if (latest) cacheSession(mergeSessionEdits(latest, next, current));
      throw cause;
    }
  }), [cacheSession, daemon.activeProfile?.id, daemon.client, daemon.phase, loadFullSession, persistOrdered, queryClient, removeRuntime]);

  const renameSession = useCallback(async (sessionId: string, title: string) => {
    const current = await loadFullSession(sessionId);
    const trimmed = title.trim();
    const next = {
      ...current,
      title: trimmed || 'New task',
      updated_at: clock.nowSeconds(),
    };
    cacheSession(next);
    await persistOrdered(next);
  }, [cacheSession, loadFullSession, persistOrdered]);

  const deleteSession = useCallback(async (sessionId: string) => {
    const client = daemon.client;
    const profileId = daemon.activeProfile?.id;
    if (!client || !profileId || daemon.phase !== 'connected') {
      throw new Error('launcher-daemon is disconnected');
    }
    const runtime = entries.current.get(sessionId);
    if (runtime) {
      await client.request({ type: 'closeSession' }, sessionId, runtime.runtimeId).catch(() => {});
      removeRuntime(sessionId);
    }
    const timer = persistTimers.current.get(sessionId);
    if (timer) clearTimeout(timer);
    persistTimers.current.delete(sessionId);
    await persistTails.current.get(sessionId)?.catch(() => {});
    await removeDaemonSession(client, sessionId);
    setSubagents((values) => removeKey(values, sessionId));
    queryClient.removeQueries({ queryKey: daemonKeys.session(profileId, sessionId) });
    queryClient.setQueryData<TaskState>(daemonKeys.taskState(profileId), (current) => (
      current
        ? { ...current, sessions: current.sessions.filter((item) => item.id !== sessionId) }
        : current
    ));
    setErrors((values) => removeKey(values, sessionId));
  }, [daemon.activeProfile?.id, daemon.client, daemon.phase, queryClient, removeRuntime]);

  const removeQueuedMessage = useCallback(async (sessionId: string, messageId: string) => {
    const profileId = daemon.activeProfile?.id;
    if (!profileId) throw new Error('launcher-daemon is disconnected');
    const current = queryClient.getQueryData<AgentSession>(
      daemonKeys.session(profileId, sessionId),
    );
    if (!current) return;
    const next = {
      ...current,
      queued_messages: (current.queued_messages ?? []).filter((item) => item.id !== messageId),
    };
    cacheSession(next);
    await persistOrdered(next);
  }, [cacheSession, daemon.activeProfile?.id, persistOrdered, queryClient]);

  const dismissError = useCallback((sessionId: string) => {
    setErrors((values) => removeKey(values, sessionId));
  }, []);

  // A request in flight when the socket drops rejects with a transport error.
  // The connection banner owns that outage; once the link is live again the
  // task must not keep displaying the old rejection indefinitely.
  useEffect(() => {
    if (!hasRecoveredDisconnectError) return;
    setErrors(clearDaemonDisconnectErrors);
  }, [hasRecoveredDisconnectError]);

  // After a reconnect the daemon replays whatever each followed runtime
  // emitted while the link was down, so streams resume by themselves. What
  // it cannot replay is a runtime that no longer exists (the daemon
  // restarted) or one another client replaced: confirm each entry's runtime
  // and either drop it, so the next prompt starts fresh, or follow the new
  // one, whose events are already buffered on the client.
  useEffect(() => {
    const client = daemon.client;
    const profileId = daemon.activeProfile?.id;
    if (!client || !profileId || daemon.phase !== 'connected') return;
    if (daemon.connections <= 1 || revalidatedConnections.current === daemon.connections) return;
    revalidatedConnections.current = daemon.connections;
    for (const [sessionId, entry] of entries.current) {
      void attachDaemonSession(client, sessionId).then((attached) => {
        if (entries.current.get(sessionId) !== entry) return;
        if (attached?.runtimeId === entry.runtimeId) {
          if (attached.subagents) entry.restoreSubagents?.(attached.subagents);
          return;
        }
        removeRuntime(sessionId);
        if (attached) {
          const current = queryClient.getQueryData<AgentSession>(
            daemonKeys.session(profileId, sessionId),
          );
          if (current) subscribe(current, attached.runtimeId, attached);
        }
        void queryClient.invalidateQueries({
          queryKey: daemonKeys.session(profileId, sessionId),
        });
      }).catch(() => {});
    }
  }, [
    daemon.activeProfile?.id,
    daemon.client,
    daemon.connections,
    daemon.phase,
    queryClient,
    removeRuntime,
    subscribe,
  ]);

  useEffect(() => daemon.client?.service?.registerSaveGuard(() =>
    !optionChanges.current.busy && !persistTails.current.size && !persistTimers.current.size && !drainingQueues.current.size &&
    ![...pendingSteers.current.values()].some((entries) => entries.length > 0)
  ), [daemon.client]);

  // Another client (the desktop, the web app) persisting a session announces
  // itself through taskStateChanged. Refetch any hydrated session we are not
  // already following live, so watching a desktop-driven task stays current.
  useEffect(() => {
    const client = daemon.client;
    const profileId = daemon.activeProfile?.id;
    if (!client || !profileId) return;
    return client.subscribeTaskState(() => {
      void queryClient.invalidateQueries({
        queryKey: ['daemon', profileId, 'session'],
        predicate: (query) => {
          const sessionId = query.queryKey[3];
          return typeof sessionId === 'string' && !entries.current.has(sessionId);
        },
      });
    });
  }, [daemon.activeProfile?.id, daemon.client, queryClient]);

  useEffect(() => {
    setRuntimes({});
    setSubagents({});
    setPermissions({});
    setUserInputs({});
    setErrors({});
    const ownedKey = profileScopeKey;
    const bucket = buckets.current.getOrCreate(ownedKey, () => new MobileRuntimeBucket());
    bucket.revalidatedConnections = 0;
    return () => {
      buckets.current.dispose(ownedKey, (b) => b.dispose());
    };
  }, [profileScopeKey, daemon.client]);

  useEffect(() => () => {
    buckets.current.disposeAll((bucket) => bucket.dispose());
  }, []);

  return (
    <RuntimeContext.Provider value={{
      subagents,
      stopSubagent,
      runtimes,
      permissions,
      userInputs,
      errors,
      attachSession,
      sendPrompt,
      steerPrompt,
      createTask,
      cancel,
      respond,
      respondUserInput,
      updateSessionOptions,
      sendGoalOperation,
      renameSession,
      deleteSession,
      removeQueuedMessage,
      dismissError,
    }}>
      {children}
    </RuntimeContext.Provider>
  );
}

export function useRuntime() {
  const context = useContext(RuntimeContext);
  if (!context) throw new Error('useRuntime must be used inside RuntimeProvider');
  return context;
}

function publicRuntime(entry: RuntimeEntry): MobileRuntime {
  return {
    runtimeId: entry.runtimeId,
    supportsSteer: entry.supportsSteer,
    starting: entry.starting,
    running: entry.running,
  };
}

function removeKey<T>(record: Record<string, T | undefined>, key: string): Record<string, T | undefined> {
  const next = { ...record };
  delete next[key];
  return next;
}

function errorMessage(cause: unknown): string {
  return cause instanceof Error && cause.message.trim() ? cause.message : String(cause);
}
