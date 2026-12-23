import { afterEach, describe, expect, mock, test } from 'bun:test';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import type { AgentSession, BackgroundWorkItem, Command, ResponsePayload, SequencedEvent, LauncherClient } from '@launcher/client';
import { reduceRuntimeEvent } from '@launcher/client/event-reducer';
import { renderToStaticMarkup } from 'react-dom/server';

import { daemonKeys, hydrateSession } from './daemon-api';
import { beginTurn, createSession } from './mobile-runtime';

let activeDaemon: { activeProfile: { id: string }; client: LauncherClient; phase: 'connected' };
mock.module('./daemon-context', () => ({ useDaemon: () => activeDaemon }));
mock.module('expo-crypto', () => ({ randomUUID: () => crypto.randomUUID() }));
mock.module('./composer-preferences-store', () => ({ persistentStorageSync: () => null }));

const { RuntimeProvider, useRuntime } = await import('./runtime-context');
const cleanups: Array<() => Promise<void>> = [];

afterEach(async () => {
  for (const cleanup of cleanups.splice(0)) await cleanup();
});

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => { resolve = done; });
  return { promise, resolve };
}

function fixture(options: { attached?: boolean; receipts?: boolean; managed?: boolean; applied?: Promise<ResponsePayload>; failSave?: boolean } = {}) {
  let nextId = 0;
  const clock = {
    nowSeconds: () => 100,
    nowMillis: () => 100_000,
    randomUUID: () => `id-${++nextId}`,
  };
  let sequence = 0;
  let history = createSession('project', 'codex', false, clock);
  function event(kind: string, payload: SequencedEvent['event']['payload']): SequencedEvent {
    return {
      sessionId: history.id,
      runtimeId: 'runtime',
      epoch: 'epoch',
      sequence: ++sequence,
      event: { kind, payload },
    };
  }
  history = beginTurn(history, 'Previous request', clock);
  history = reduceRuntimeEvent(history, event('turnStarted', null), clock).session;
  history = reduceRuntimeEvent(history, event('textDelta', 'Previous answer'), clock).session;
  history = reduceRuntimeEvent(history, event('turnFinished', { success: true }), clock).session;
  history = beginTurn(history, 'Current request', clock);
  history = reduceRuntimeEvent(history, event('turnStarted', null), clock).session;
  history = reduceRuntimeEvent(history, event('textDelta', 'Streaming response'), clock).session;
  const skeleton: AgentSession = {
    ...history,
    messages: [],
    turns: [],
    transcript_blocks: [],
    runtime_event_cursor: null,
  };
  const hydration = deferred<AgentSession | null>();
  const commands: Command[] = [];
  let listener: ((event: SequencedEvent) => void) | undefined;
  let recover: Parameters<LauncherClient['subscribe']>[3];
  const client = {
    connected: true,
    daemonInfo: { capabilities: options.managed ? ['daemonRuntime', 'providerReceipts'] : options.receipts ? ['providerReceipts'] : [] },
    request: async (command: Command): Promise<ResponsePayload> => {
      commands.push(command);
      switch (command.type) {
        case 'hydrateSession':
          return { type: 'session', session: await hydration.promise };
        case 'attachSession':
          return { type: 'sessionRuntime', runtimeId: options.attached === false ? null : 'runtime', supportsSteer: true };
        case 'readRuntimeOptions':
          return { type: 'runtimeOptions', revision: 7, restartRequired: false, options: {
            mode: 'ask', model: 'actual', serviceTier: null, reasoningEffort: null, contextWindow: null,
          } };
        case 'getSettings':
          return { type: 'settings', settings: {
            provider_binary_overrides: {}, disabled_providers: [],
            computer_use_enabled: false, computer_use_allowed_apps: [],
          } };
        case 'loadTaskState':
          return {
            type: 'taskState',
            defaultCwd: '/repo',
            projectlessRoot: null,
            projects: [{ id: 'project', name: 'Project', path: '/repo', created_at: 0 }],
            sessions: [history],
          };
        case 'probeProvider':
          return {
            type: 'providerProbe', version: null,
            probe: { provider: 'codex', installed: true, path: '/bin/codex', models: [], agent_presets: [] },
          };
        case 'applyOptions':
          return options.applied ?? { type: 'ack' };
        case 'start':
          return { type: 'started', supportsSteer: true };
        case 'saveTaskState':
          if (options.failSave) throw new Error('save refused');
          return { type: 'taskStateSaved', sessions: command.sessions };
        default:
          return { type: 'ack' };
      }
    },
    subscribe: (_sessionId: string, _runtimeId: string, next: typeof listener, restored: typeof recover) => {
      listener = next;
      recover = restored;
      return () => { listener = undefined; recover = undefined; };
    },
  } as unknown as LauncherClient;
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity } } });
  const key = daemonKeys.session('profile', history.id);
  activeDaemon = { activeProfile: { id: 'profile' }, client, phase: 'connected' };
  let runtime!: ReturnType<typeof useRuntime>;
  function CaptureRuntime() {
    runtime = useRuntime();
    return null;
  }
  // Capture the real runtime callbacks without mounting a native view tree.
  // The tests exercise their refs, subscriptions and actual query-cache writes.
  renderToStaticMarkup(
    <QueryClientProvider client={queryClient}>
      <RuntimeProvider><CaptureRuntime /></RuntimeProvider>
    </QueryClientProvider>,
  );
  cleanups.push(async () => {
    await runtime.deleteSession(history.id);
    queryClient.clear();
  });
  return {
    history, skeleton, hydration, commands, client, queryClient, key, runtime,
    recoverPermission(requestId: string) {
      const permission = event('permission', { requestId });
      const snapshot = reduceRuntimeEvent(history, permission, clock).session;
      queryClient.setQueryData(key, snapshot);
      recover?.(snapshot, {
        type: 'sessionRuntime', runtimeId: 'runtime', supportsSteer: true, pendingChallenges: [permission],
      });
    },
    emit(kind: string, payload: SequencedEvent['event']['payload']) {
      if (!listener) throw new Error('The runtime is not subscribed');
      listener(event(kind, payload));
    },
    current: () => queryClient.getQueryData<AgentSession>(key)!,
  };
}

describe('mobile runtime history', () => {
  test('a refetch during the stream buffer cannot skip work cleanup or replay the main text', async () => {
    const f = fixture();
    f.queryClient.setQueryData(f.key, f.history);
    await f.runtime.attachSession(f.history);
    const key = { kind: 'subagent', providerId: 'one' };
    f.emit('backgroundWork', { type: 'upsert', key, title: 'Review', status: 'running' });
    f.emit('textDelta', ' tail');
    f.emit('backgroundWork', { type: 'outputDelta', key, delta: 'child result' });
    // The fetched projection already contains the text and process exit.
    // The matching runtime entry still needs to be retired.
    const cursor = f.history.runtime_event_cursor!;
    f.queryClient.setQueryData(f.key, {
      ...f.history,
      messages: f.history.messages.map((message) => message.streaming
        ? { ...message, content: message.content + ' tail', streaming: false } : message),
      runtime_event_cursor: { ...cursor, sequence: cursor.sequence + 4 },
    });
    f.emit('processExited', null);
    expect(f.current().messages.at(-1)?.content).toBe('Streaming response tail');
    expect(f.current().runtime_event_cursor?.sequence).toBe(cursor.sequence + 4);
    await f.runtime.attachSession(f.current());
    expect(f.commands.filter((command) => command.type === 'attachSession')).toHaveLength(2);
  });

  test('routes child output and stop requests separately from a streaming reply', async () => {
    const f = fixture();
    f.queryClient.setQueryData(f.key, f.history);
    await f.runtime.attachSession(f.history);
    const item: BackgroundWorkItem = {
      key: { kind: 'subagent', providerId: 'one' }, title: 'Review', status: 'running',
      role: 'reviewer', model: null, parentId: null, originActivityId: 'spawn',
      command: 'Review changes', cwd: null, detail: null, exitCode: null,
      startedAtMs: 10, updatedAtMs: 20, durationMs: null,
      output: null, outputTruncated: false, background: true, canStop: true, controlId: 'child',
    };
    f.emit('backgroundWork', { type: 'upsert', ...item, key: { ...item.key } });
    f.emit('textDelta', ' continues');
    f.emit('backgroundWork', { type: 'outputDelta', key: { ...item.key }, delta: 'child result' });
    await f.runtime.stopSubagent(f.history.id, { ...item, controlId: null });
    await f.runtime.stopSubagent(f.history.id, { ...item, canStop: false });
    await f.runtime.stopSubagent(f.history.id, item);
    expect(f.commands.filter((command) => command.type === 'stopBackgroundWork'))
      .toEqual([{ type: 'stopBackgroundWork', key: item.key, controlId: 'child' }]);
    f.emit('turnFinished', { success: true });
    expect(f.current().messages.map((message) => message.content)).toEqual([
      'Previous request', 'Previous answer', 'Current request', 'Streaming response continues',
    ]);
    expect(f.current().runtime_event_cursor?.sequence).toBe(f.history.runtime_event_cursor!.sequence + 4);
  });

  test('answers a recovered approval and keeps a newer prompt when a reply is in flight', async () => {
    const f = fixture();
    f.queryClient.setQueryData(f.key, f.history);
    await f.runtime.attachSession(f.history);
    f.recoverPermission('recovered');
    await f.runtime.respond(f.history.id, 'recovered', 'allow');
    expect(f.current().status).toBe('working');
    f.emit('permission', { requestId: 'p1' });
    const response = f.runtime.respond(f.history.id, 'p1', 'allow');
    f.emit('permission', { requestId: 'p2' });
    await response;
    expect(f.current().status).toBe('waiting');
    f.emit('userInputRequested', { requestId: 'q1', questions: [{ id: 'q', question: 'Where?' }] });
    await f.runtime.respond(f.history.id, 'p2', 'allow');
    expect(f.current().status).toBe('waiting');
    const input = f.runtime.respondUserInput(f.history.id, 'q1', []);
    f.emit('turnFinished', { success: true });
    await input;
    expect(f.current().status).toBe('idle');
  });

  test('creates a task with expanded provider text while retaining its slash command for display', async () => {
    const f = fixture({ attached: false });
    const session = await f.runtime.createTask('project', 'codex', false, '/deploy production', {}, '$deploy production');
    cleanups.push(() => f.runtime.deleteSession(session.id));
    expect(f.commands.find((command) => command.type === 'prompt'))
      .toMatchObject({ prompt: '$deploy production' });
    expect(session.messages[0]).toMatchObject({ content: '$deploy production', display_content: '/deploy production' });
  });

  test('keeps expanded command content separate from display text when steering', async () => {
    const f = fixture();
    f.queryClient.setQueryData(f.key, f.history);
    await f.runtime.attachSession(f.history);
    await f.runtime.steerPrompt(f.history, '/review changes', [], 'Review changes carefully');
    expect(f.commands.find((command) => command.type === 'steer'))
      .toEqual({ type: 'steer', prompt: 'Review changes carefully' });
    f.emit('steerAccepted', { message: 'Review changes carefully' });
    expect(f.current().messages.at(-1))
      .toMatchObject({ content: 'Review changes carefully', display_content: '/review changes' });
  });

  test('an options reply cannot roll a concurrent permission or text delta back', async () => {
    const pending = deferred<ResponsePayload>();
    const f = fixture({ receipts: true, applied: pending.promise });
    f.queryClient.setQueryData(f.key, f.history);
    await f.runtime.attachSession(f.history);
    const applying = f.runtime.updateSessionOptions(f.history.id, { runtimeMode: 'ask' });
    await Promise.resolve();
    f.emit('textDelta', ' + more');
    f.emit('permission', { requestId: 'approve', title: 'Allow?', options: [] });
    pending.resolve({ type: 'optionsApplied', applied: true, revision: 1, fields: { mode: 'applied' } });
    await applying;
    expect(f.current().messages.at(-1)?.content).toBe('Streaming response + more');
    expect(f.current()).toMatchObject({ status: 'waiting', runtime_mode: 'ask' });
    expect(f.commands.at(-1)).toMatchObject({ type: 'saveTaskState', sessions: [{ status: 'waiting' }] });
  });

  test('a failed task save cannot claim a confirmed permission change was rolled back', async () => {
    const f = fixture({
      receipts: true,
      applied: Promise.resolve({ type: 'optionsApplied', applied: true, revision: 1, fields: { mode: 'applied' } }),
      failSave: true,
    });
    f.queryClient.setQueryData(f.key, f.history);
    await f.runtime.attachSession(f.history);
    await expect(f.runtime.updateSessionOptions(f.history.id, { runtimeMode: 'ask' })).rejects.toThrow('save refused');
    expect(f.current().runtime_mode).toBe('ask');
    await expect(f.runtime.steerPrompt(f.history, 'unsafe')).rejects.toThrow('save refused');
    expect(f.commands.some((c) => c.type === 'steer' || c.type === 'prompt')).toBe(false);
  });

  test('a warm prompt waits for permission acknowledgement and carries its revision without another snapshot', async () => {
    const pending = deferred<ResponsePayload>();
    const f = fixture({ receipts: true, applied: pending.promise });
    const idle = reduceRuntimeEvent(f.history, {
      sessionId: f.history.id, runtimeId: 'runtime', epoch: 'epoch', sequence: 8,
      event: { kind: 'turnFinished', payload: { success: true } },
    }).session;
    f.queryClient.setQueryData(f.key, idle);
    await f.runtime.attachSession(idle);
    const change = f.runtime.updateSessionOptions(idle.id, { runtimeMode: 'ask' });
    const prompt = f.runtime.sendPrompt(idle, '/review', [], 'review in this workspace');
    await Promise.resolve();
    expect(f.commands.some((c) => c.type === 'prompt')).toBe(false);
    pending.resolve({ type: 'optionsApplied', applied: true, revision: 3, fields: { mode: 'applied' } });
    await Promise.all([change, prompt]);
    expect(f.commands.filter((c) => c.type === 'saveTaskState')).toHaveLength(1);
    expect(f.commands.at(-1)).toMatchObject({
      type: 'prompt', prompt: 'review in this workspace',
      context: { displayContent: '/review', expected: { mode: 'ask' }, revision: 3 },
    });
  });

  test('receipts from a second observer preserve attachments and a single queue identity', async () => {
    const f = fixture({ receipts: true });
    f.queryClient.setQueryData(f.key, f.history);
    await f.runtime.attachSession(f.history);
    const file = { path: '/repo/info', mention: 'info', name: 'info', is_dir: false, is_image: false };
    await f.runtime.steerPrompt(f.history, '/read', [file], 'review @info');
    const request = f.commands.find((c) => c.type === 'steer');
    if (request?.type !== 'steer' || !request.submission) throw new Error('Missing steer identity');
    const { turnId, submission } = request;
    expect(turnId).toBe(f.history.turns.at(-1)?.id);
    expect(request.context?.expected.mode).toBe(f.history.runtime_mode);
    expect(submission).toMatchObject({ content: 'review @info', display_content: '/read', attachments: [file] });
    const payload = { turnId: turnId!, submission, outcome: 'queued' };
    f.emit('steerReceipt', payload);
    f.emit('steerReceipt', payload);
    expect(f.current().queued_messages).toEqual([submission]);
    expect(f.commands.filter((c) => c.type === 'saveTaskState')).toHaveLength(0);
  });

  test('the daemon owns live options, cancellation targets and draining after a late steer', async () => {
    const f = fixture({ managed: true });
    f.queryClient.setQueryData(f.key, f.history);
    await f.runtime.attachSession(f.history);
    expect(f.current()).toMatchObject({ runtime_mode: 'ask', model: 'actual' });
    const turnId = f.history.turns.at(-1)!.id;
    await f.runtime.cancel(f.history.id, 'previous-turn');
    expect(f.commands.some(c => c.type === 'cancelTurn')).toBe(false);
    await f.runtime.cancel(f.history.id);
    expect(f.commands.at(-1)).toEqual({ type: 'cancelTurn', turnId });
    f.emit('turnFinished', { success: true });
    f.emit('steerReceipt', { turnId, submission: { id: 'later', content: 'pending', created_at: 100 }, outcome: 'queued' });
    await Bun.sleep(1);
    expect(f.commands.filter(cmd => cmd.type === 'prompt' || cmd.type === 'saveTaskState')).toEqual([]);
    expect(f.current().queued_messages?.[0]?.id).toBe('later');
  });

  test('a steer queued just after completion drains once with its original id', async () => {
    const f = fixture({ receipts: true });
    f.queryClient.setQueryData(f.key, f.history);
    await f.runtime.attachSession(f.history);
    f.emit('turnFinished', { success: true });
    await Bun.sleep(1);
    const receipt = {
      turnId: f.history.turns.at(-1)!.id,
      submission: { id: 'late', content: 'native body', display_content: '/review', created_at: 100 },
      outcome: 'queued',
    };
    f.emit('steerReceipt', receipt);
    f.emit('steerReceipt', receipt);
    await Bun.sleep(1);
    expect(f.commands.filter((cmd) => cmd.type === 'prompt')).toMatchObject([
      { messageId: 'late', prompt: 'native body', context: { displayContent: '/review' } },
    ]);
  });

  test('queues expanded command content without starting another provider turn', async () => {
    const f = fixture();
    f.queryClient.setQueryData(f.key, f.history);
    const session = await f.runtime.sendPrompt(f.history, '/review changes', [], 'Review changes carefully');
    expect(session.queued_messages?.at(-1))
      .toMatchObject({ content: 'Review changes carefully', display_content: '/review changes' });
    expect(f.commands.some((command) => command.type === 'prompt')).toBe(false);
  });

  test('sends a goal operation to a live runtime without adding a prompt', async () => {
    const f = fixture();
    f.queryClient.setQueryData(f.key, f.history);
    await f.runtime.sendGoalOperation(f.history, { kind: 'set', objective: null, status: 'paused', replace: false });
    expect(f.commands.at(-1)).toEqual({ type: 'goal', operation: { kind: 'set', objective: null, status: 'paused', replace: false } });
    expect(f.current().messages).toEqual(f.history.messages);
    expect(f.commands.some((command) => command.type === 'prompt')).toBe(false);
  });

  test('starts a provider for a fresh goal and applies its native updates', async () => {
    const f = fixture({ attached: false });
    const fresh = { ...f.history, messages: [], turns: [], transcript_blocks: [], status: 'idle' as const };
    f.queryClient.setQueryData(f.key, fresh);
    await f.runtime.sendGoalOperation(fresh, { kind: 'set', objective: 'Ship mobile', status: 'active', replace: false });
    expect(f.commands.find((command) => command.type === 'start'))
      .toMatchObject({ options: { cwd: '/repo', provider: 'codex' } });
    expect(f.commands.at(-1)).toEqual({ type: 'goal', operation: { kind: 'set', objective: 'Ship mobile', status: 'active', replace: false } });
    expect(f.commands.some((command) => command.type === 'prompt')).toBe(false);
    f.emit('goalUpdated', { objective: 'Ship mobile', status: 'active', tokensUsed: 0, timeUsedSeconds: 0 });
    expect(f.current().thread_goal?.objective).toBe('Ship mobile');
    expect(f.current().messages).toEqual([]);
  });

  test('preserves history across two desktop steers after attaching from a list placeholder', async () => {
    const f = fixture();
    const loading = f.queryClient.fetchQuery({
      queryKey: f.key,
      queryFn: () => hydrateSession(f.client, f.history.id),
    });
    const attaching = f.runtime.attachSession(f.skeleton);
    await Promise.resolve();
    const commandsBeforeHydration = f.commands.map((command) => command.type);
    f.hydration.resolve(f.history);
    await loading;
    await attaching;

    f.emit('textDelta', ' before steering');
    f.emit('availableCommands', []);
    // The runtime outlives the screen's query-cache entry.
    f.queryClient.removeQueries({ queryKey: f.key });
    f.emit('steerAccepted', { message: 'First desktop steer' });
    f.emit('steerAccepted', { message: 'Second desktop steer' });

    expect(f.current().messages.map((message) => message.content)).toEqual([
      'Previous request', 'Previous answer', 'Current request',
      'Streaming response before steering', 'First desktop steer', 'Second desktop steer',
    ]);
    expect(f.current().turns).toEqual(f.history.turns);
    expect(commandsBeforeHydration).toEqual(['hydrateSession']);
    expect(f.commands.filter((command) => command.type === 'hydrateSession')).toHaveLength(1);
  });

  test('keeps the latest streamed history when the query cache is evicted before two desktop steers', async () => {
    const f = fixture();
    f.queryClient.setQueryData(f.key, f.history);
    await f.runtime.attachSession(f.history);
    f.emit('textDelta', ' before steering');
    // An interactive event flushes pending streaming text immediately.
    f.emit('availableCommands', []);
    f.queryClient.removeQueries({ queryKey: f.key });
    f.emit('steerAccepted', { message: 'First desktop steer' });
    f.emit('steerAccepted', { message: 'Second desktop steer' });
    f.emit('textDelta', 'Continued response');
    f.emit('availableCommands', []);

    expect(f.current().messages.map((message) => message.content)).toEqual([
      'Previous request', 'Previous answer', 'Current request',
      'Streaming response before steering', 'First desktop steer', 'Second desktop steer',
      'Continued response',
    ]);
    expect(f.current().turns).toEqual(f.history.turns);
  });
});
