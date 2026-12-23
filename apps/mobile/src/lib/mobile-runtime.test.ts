import { describe, expect, test } from 'bun:test';
import type { AgentSession, BranchSnapshot, MessageAttachment, Project, SequencedEvent } from '@launcher/client';

import {
  applySessionOptions,
  beginTurn,
  createSession,
  createResumedSession,
  gitWorkspacePath,
  newTaskWorkspace,
  queueSubmission,
  requestPanelKey,
  runtimeEventAlreadyApplied,
  sessionBusy,
  sessionCwd,
  sessionIsRunning,
  shouldApplyRuntimeEvent,
} from './mobile-runtime';

describe('mobile workspace selection', () => {
  const project: Project = { id: 'p', name: 'Launcher', path: '/launcher', created_at: 1 };
  const worktree = { projectId: project.id, baseBranch: 'release' };
  const snapshot: BranchSnapshot = {
    repository: project.path, current: 'main', default_branch: 'main', detached_head: null,
    branches: [{ name: 'release', checked_out_elsewhere: false }], additions: 0, deletions: 0,
  };
  const local = { isolated: false, baseBranch: null, waiting: false };

  test('a plain folder or project switch discards both isolation and its base branch', () => {
    expect(newTaskWorkspace(project.id, worktree, null)).toEqual(local);
    expect(newTaskWorkspace('other', worktree, undefined)).toEqual(local);
    expect(newTaskWorkspace('other', worktree, snapshot)).toEqual(local);
  });

  test('only an isolated task waits for Git detection and keeps its requested base branch', () => {
    expect(newTaskWorkspace(project.id, null, undefined)).toEqual(local);
    expect(newTaskWorkspace(project.id, worktree, undefined)).toEqual({
      isolated: true, baseBranch: 'release', waiting: true,
    });
    const choice = newTaskWorkspace(project.id, worktree, snapshot);
    expect(choice.waiting).toBe(false);
    const created = createSession(project.id, 'codex', choice.isolated, {
      nowSeconds: () => 50,
      randomUUID: () => 'new-session',
    }, choice);
    expect(created.workspace).toEqual({ kind: 'newWorktree', baseBranch: 'release' });
  });

  test('avoids probing placeholders and projectless folders, and reviews the actual checkout', () => {
    expect(gitWorkspacePath(undefined, null)).toBeNull();
    expect(gitWorkspacePath({ ...project, name: 'No project' }, null)).toBeNull();
    expect(gitWorkspacePath({ ...project, path: '/scratch/task' }, '/scratch/')).toBeNull();
    expect(gitWorkspacePath(project, '/launch')).toBe(project.path);
    expect(gitWorkspacePath(project, null, session({
      workspace: { kind: 'newWorktree', baseBranch: null },
    }))).toBeNull();
    expect(gitWorkspacePath(project, null, session({
      workspace: { kind: 'worktree', path: '/elsewhere', branch: 'release' },
    }))).toBe('/elsewhere');
  });
});

describe('mobile runtime projection', () => {
  test('a replacement approval or question gets independent button and form state', () => {
    const key = requestPanelKey('session', 'p2');
    expect(requestPanelKey('session', 'p2')).toBe(key);
    expect(requestPanelKey('session', 'p1')).not.toBe(key);
    expect(requestPanelKey('other', 'p2')).not.toBe(key);
  });

  test('drains a queued message under its original id in the same snapshot', () => {
    let id = 0;
    const clock = { nowSeconds: () => 42, randomUUID: () => String(++id) };
    const queued = queueSubmission(queueSubmission(session(), 'first', clock), 'next', clock);
    const started = beginTurn(queued, 'first', clock, [], undefined, '1');
    expect(started.messages.at(-1)?.id).toBe('1');
    expect(started.queued_messages?.map((message) => message.id)).toEqual(['2']);
    expect(queued.queued_messages).toHaveLength(2);
  });
  test('imports provider history with the native resume cursor and project context', () => {
    const existing = session();
    const resumed = createResumedSession('project', {
      cursor: { provider: 'codex', threadId: 'native-thread' },
      title: 'Terminal task', cwd: '/repo', created_at: 10, updated_at: 20,
    }, { messages: existing.messages, turns: existing.turns }, 'ask', {
      nowSeconds: () => 42, randomUUID: () => 'resumed-task',
    });
    expect(resumed).toMatchObject({
      id: 'resumed-task', project_id: 'project', provider: 'codex', runtime_mode: 'ask',
      auto_title: 'Terminal task', provider_cursor: { provider: 'codex', threadId: 'native-thread' },
      created_at: 10, updated_at: 20, messages: existing.messages, turns: existing.turns,
    });
  });
  test('begins a turn with a user message and prompt-derived title', () => {
    let id = 0;
    const started = beginTurn(session(), '  Fix the mobile reconnect race  ', {
      nowSeconds: () => 42,
      randomUUID: () => `id-${++id}`,
    });
    expect(started.status).toBe('connecting');
    expect(started.auto_title).toBe('Fix the mobile reconnect race');
    expect(started.messages.at(-1)).toMatchObject({
      id: 'id-2',
      turn_id: 'id-1',
      content: 'Fix the mobile reconnect race',
      created_at: 42,
    });
    expect(started.turns.at(-1)).toMatchObject({ id: 'id-1', status: 'running' });
  });

  test('keeps attachment presentation separate from the provider prompt', () => {
    let id = 0;
    const started = beginTurn(session(), 'Review this', {
      nowSeconds: () => 42,
      randomUUID: () => `id-${++id}`,
    }, [attachment]);
    expect(started.messages.at(-1)).toMatchObject({
      content: 'Review this @/daemon/file.png',
      display_content: 'Review this',
      attachments: [attachment],
    });
  });

  test('inline paths preserve UTF-16 positions and reach the agent exactly once', () => {
    let id = 0;
    const prefix = '🙂 看 ';
    const path = '/daemon/an image.png';
    const tagged: MessageAttachment = {
      ...attachment, path, mention: path,
      tag: { id: 'item', source: 'managed', start: prefix.length, end: prefix.length + path.length },
    };
    const started = beginTurn(session(), prefix + path, {
      nowSeconds: () => 42, randomUUID: () => `id-${++id}`,
    }, [tagged]);
    expect(started.messages.at(-1)).toMatchObject({ content: prefix + path, attachments: [tagged] });
  });

  test('allows an attachment-only turn and uses its name for the title', () => {
    let id = 0;
    const started = beginTurn(session(), '', {
      nowSeconds: () => 42,
      randomUUID: () => `id-${++id}`,
    }, [attachment]);
    expect(started.auto_title).toBe('file.png');
    expect(started.messages.at(-1)).toMatchObject({
      content: '@/daemon/file.png',
      display_content: '',
      attachments: [attachment],
    });
  });

  test('uses a worktree path and rejects replayed runtime events', () => {
    const project: Project = { id: 'p', name: 'Launcher', path: '/launcher', created_at: 1 };
    const current = session({
      workspace: { kind: 'worktree', path: '/launcher-worktree', branch: 'mobile' },
      runtime_event_cursor: { runtime_id: 'runtime', epoch: 'epoch', sequence: 4 },
    });
    const event = {
      sessionId: current.id,
      runtimeId: 'runtime',
      epoch: 'epoch',
      sequence: 4,
      event: { kind: 'textDelta', payload: 'duplicate' },
    } satisfies SequencedEvent;
    expect(sessionCwd(current, project)).toBe('/launcher-worktree');
    expect(runtimeEventAlreadyApplied(current, event)).toBe(true);
  });

  test('replays a pending control request after an app restart', () => {
    const current = session({
      status: 'waiting',
      runtime_event_cursor: { runtime_id: 'runtime', epoch: 'epoch', sequence: 4 },
    });
    const permission = {
      sessionId: current.id,
      runtimeId: 'runtime',
      epoch: 'epoch',
      sequence: 4,
      event: { kind: 'permission', payload: {} },
    } satisfies SequencedEvent;
    const text = {
      ...permission,
      event: { kind: 'textDelta', payload: 'duplicate' },
    } satisfies SequencedEvent;
    expect(shouldApplyRuntimeEvent(current, permission)).toBe(true);
    expect(shouldApplyRuntimeEvent(current, permission, false)).toBe(false);
    expect(shouldApplyRuntimeEvent(current, text)).toBe(false);
    expect(shouldApplyRuntimeEvent({ ...current, status: 'working' }, permission)).toBe(false);
  });

  test('creates a provider-neutral isolated draft', () => {
    const created = createSession('project', 'claude', true, {
      nowSeconds: () => 50,
      randomUUID: () => 'new-session',
    });
    expect(created).toMatchObject({
      id: 'new-session',
      project_id: 'project',
      provider: 'claude',
      workspace: { kind: 'newWorktree' },
      runtime_mode: 'fullAccess',
      status: 'idle',
    });
  });

  test('creates a draft carrying the chosen model traits and access mode', () => {
    const created = createSession('project', 'codex', false, {
      nowSeconds: () => 50,
      randomUUID: () => 'new-session',
    }, {
      model: 'gpt-5-codex',
      reasoningEffort: 'high',
      serviceTier: 'fast',
      contextWindow: '1m',
      runtimeMode: 'ask',
    });
    expect(created).toMatchObject({
      model: 'gpt-5-codex',
      reasoning_effort: 'high',
      service_tier: 'fast',
      context_window: '1m',
      runtime_mode: 'ask',
    });
  });

  test('queues a submission while a turn is live', () => {
    let id = 0;
    const busy = session({ status: 'working' });
    expect(sessionBusy(busy)).toBe(true);
    const queued = queueSubmission(busy, 'follow up', {
      nowSeconds: () => 99,
      randomUUID: () => `queued-${++id}`,
    });
    expect(queued.queued_messages).toEqual([{
      id: 'queued-1',
      content: 'follow up',
      display_content: null,
      attachments: [],
      created_at: 99,
    }]);
    expect(queued.updated_at).toBe(99);
    expect(busy.queued_messages ?? []).toEqual([]);
  });

  test('uses a hydrated turn to correct a lagging running status', () => {
    expect(sessionIsRunning(session({ status: 'working', turns: [] }))).toBe(true);
    expect(sessionIsRunning(session({
      status: 'working',
      turns: [{
        id: 'running',
        turn_count: 1,
        status: 'running',
        provider_turn_started: true,
        provider_resume_at: null,
        started_at: 10,
        completed_at: null,
      }],
    }))).toBe(true);
    expect(sessionIsRunning(session({
      status: 'working',
      turns: [{
        id: 'completed',
        turn_count: 1,
        status: 'completed',
        provider_turn_started: true,
        provider_resume_at: null,
        started_at: 10,
        completed_at: 20,
      }],
    }))).toBe(false);
  });

  test('retains attachments in a queued submission', () => {
    const queued = queueSubmission(session({ status: 'working' }), '', {
      nowSeconds: () => 99,
      randomUUID: () => 'queued',
    }, [attachment]);
    expect(queued.queued_messages).toEqual([{
      id: 'queued',
      content: '@/daemon/file.png',
      display_content: '',
      attachments: [attachment],
      created_at: 99,
    }]);
  });

  test('applies option changes without clobbering unrelated fields', () => {
    const current = session({
      model: 'old',
      reasoning_effort: 'low',
      service_tier: 'default',
      context_window: '200k',
    });
    const next = applySessionOptions(current, { model: 'new-model' }, {
      nowSeconds: () => 77,
      randomUUID: () => 'unused',
    });
    expect(next.model).toBe('new-model');
    expect(next.reasoning_effort).toBe('low');
    expect(next.service_tier).toBe('default');
    expect(next.context_window).toBe('200k');
    expect(next.runtime_mode).toBe(current.runtime_mode);
    expect(next.updated_at).toBe(77);
    const cleared = applySessionOptions(current, {
      model: null,
      reasoningEffort: null,
      serviceTier: 'fast',
      contextWindow: '1m',
    }, {
      nowSeconds: () => 78,
      randomUUID: () => 'unused',
    });
    expect(cleared.model).toBeNull();
    expect(cleared.reasoning_effort).toBeNull();
    expect(cleared.service_tier).toBe('fast');
    expect(cleared.context_window).toBe('1m');
  });
});

function session(overrides: Partial<AgentSession> = {}): AgentSession {
  return {
    id: 'session',
    title: 'New task',
    auto_title: null,
    project_id: 'p',
    workspace: { kind: 'local' },
    provider: 'codex',
    runtime_mode: 'fullAccess',
    status: 'idle',
    created_at: 1,
    updated_at: 1,
    last_reply_at: null,
    provider_cursor: null,
    messages: [],
    transcript_blocks: [],
    turns: [],
    ...overrides,
  };
}

const attachment: MessageAttachment = {
  path: '/daemon/file.png',
  mention: '/daemon/file.png',
  name: 'file.png',
  is_dir: false,
  is_image: true,
  blob_reference: 'launcher-attachment:file',
};
