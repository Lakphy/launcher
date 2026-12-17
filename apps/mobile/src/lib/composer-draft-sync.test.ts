import { describe, expect, test } from 'bun:test';
import { LauncherRpcError, type Command, type LauncherClient } from '@launcher/client';

import {
  ComposerDraftSaveTracker,
  ComposerDraftWriteQueue,
  NewTaskDrafts,
} from './composer-draft-sync';

describe('ComposerDraftSaveTracker', () => {
  test('a delayed submission can consume only the same project and edit', () => {
    const tracker = new ComposerDraftSaveTracker();
    const key = 'host:newSession:project';
    const revision = tracker.markEdited();
    tracker.markSaved(revision);
    expect(tracker.canConsume(key, key, revision)).toBe(true);
    expect(tracker.canConsume(key, 'host:newSession:other', revision)).toBe(false);
    expect(tracker.canConsume(key, 'other:newSession:project', revision)).toBe(false);
    expect(tracker.canConsume(key, null, revision)).toBe(false);
    tracker.markEdited();
    expect(tracker.canConsume(key, key, revision)).toBe(false);
  });

  test('switching hosts isolates pending New Task text, recovery receipts and target selection', () => {
    const drafts = new NewTaskDrafts(() => 'id');
    const first = drafts.forProfile('one');
    first.projectId = 'shared';
    first.text = 'private draft';
    first.tracker.markEdited();
    first.lastHydratedTarget = 'one:newSession:shared';
    const other = drafts.forProfile('two');
    expect(other.text).toBe('');
    expect(other.projectId).toBeNull();
    expect(other.lastHydratedTarget).toBeNull();
    expect(other.queue).not.toBe(first.queue);
    expect(other.tracker.pendingRevision()).toBeNull();
    other.text = 'another prompt';
    const restored = drafts.forProfile('one');
    expect(restored.text).toBe('private draft');
    expect(restored.projectId).toBe('shared');
    expect(restored.tracker.dirty).toBe(true);
    expect(restored.queue).toBe(first.queue);
  });

  test('does not persist a draft that was only hydrated from the daemon', () => {
    const tracker = new ComposerDraftSaveTracker();

    expect(tracker.dirty).toBe(false);
    expect(tracker.pendingRevision()).toBeNull();
  });

  test('becomes clean after the latest local edit is saved', () => {
    const tracker = new ComposerDraftSaveTracker();
    tracker.markEdited();

    const revision = tracker.pendingRevision();
    expect(revision).not.toBeNull();
    tracker.markSaved(revision!);

    expect(tracker.dirty).toBe(false);
    expect(tracker.pendingRevision()).toBeNull();
  });

  test('an older save cannot mark a newer edit as synchronized', () => {
    const tracker = new ComposerDraftSaveTracker();
    tracker.markEdited();
    const olderRevision = tracker.pendingRevision();
    tracker.markEdited();

    tracker.markSaved(olderRevision!);

    expect(tracker.dirty).toBe(true);
    expect(tracker.pendingRevision()).not.toBe(olderRevision);
  });

  test('a refresh started before submission cannot hydrate the old draft after deletion', () => {
    const tracker = new ComposerDraftSaveTracker();
    const refresh = tracker.cleanRevision();
    const removal = tracker.markEdited();
    expect(tracker.cleanRevision()).toBeNull();
    tracker.markSaved(removal);
    expect(tracker.dirty).toBe(false);
    expect(tracker.cleanRevision()).not.toBe(refresh);
  });
});

describe('ComposerDraftWriteQueue', () => {
  const target = { type: 'session', sessionId: 'task' } as const;
  const observed = { sessions: { task: { text: 'observed' } } };
  function fixture(...responses: (Error | string)[]) {
    const commands: Command[] = [];
    const client = {
      daemonInfo: { capabilities: ['conditionalDrafts'] },
      async request(command: Command) {
        commands.push(command);
        const response = responses.shift();
        if (response instanceof Error) throw response;
        return { type: response };
      },
    } as unknown as LauncherClient;
    let id = 0;
    let warnings = 0;
    const queue = new ComposerDraftWriteQueue(() => String(++id));
    const save = (text: string | null) => queue.save(
      client, 'key', target, text === null ? null : { text }, () => { warnings++; },
    );
    return { client, commands, queue, save, warnings: () => warnings };
  }

  test('submitting before hydration or after rejection cannot delete another draft', async () => {
    const { commands, save } = fixture(new LauncherRpcError('refused'));
    await save(null);
    expect(commands.length).toBe(0);
    await expect(save('unsent')).rejects.toThrow('refused');
    await save(null);
    expect(commands.length).toBe(1);
  });

  test('submit waits for a save and deletes only the acknowledged value', async () => {
    const { commands, save, queue } = fixture('ack', 'ack');
    expect(queue.hydrate('key', target, observed)).toBe(true);
    const update = save('newer');
    const remove = save(null);
    expect(queue.hydrate('key', target, {})).toBe(false);
    await Promise.all([update, remove]);
    expect(commands[0]).toMatchObject({ changes: [{ expected: { text: 'observed' } }] });
    expect(commands[1]).toMatchObject({
      changes: [{ expected: { text: 'newer' }, change: { target, draft: null } }],
    });
    expect(queue.busy).toBe(false);
  });

  test('submitting a text-only new task retains unsent desktop attachments', async () => {
    const { client, commands, queue } = fixture('ack');
    const project = { type: 'newSession', projectId: 'one' } as const;
    const attachments = [{ path: 'doc', name: 'doc', mention: 'doc', is_dir: false, is_image: false }];
    queue.hydrate('project', project, { new_sessions: { one: { text: 'submit', attachments } } });
    await queue.save(client, 'project', project, null, () => {});
    expect(commands[0]).toMatchObject({
      changes: [{ expected: { text: 'submit', attachments }, change: { draft: { text: '', attachments } } }],
    });
  });

  test('interrupted saves keep the original receipt despite refresh and coalesce conflicts', async () => {
    const { commands, save, queue, warnings } = fixture(new Error('offline'), 'draftConflicts', 'draftConflicts');
    await expect(save('unsent')).rejects.toThrow('offline');
    expect(queue.hydrate('key', target, observed)).toBe(false);
    await save('local');
    expect(queue.hydrate('key', target, observed)).toBe(false);
    await save('continued');
    for (const command of commands) {
      expect(command).toMatchObject({ type: 'compareComposerDraftChanges', changes: [{ writeId: '1' }] });
    }
    expect(warnings()).toBe(1);
  });

  test('a submit-time removal waits for the older debounced write', async () => {
    const queue = new ComposerDraftWriteQueue();
    const order: string[] = [];
    let finishDraft!: () => void;
    let noteDraftStarted!: () => void;
    const draftFinished = new Promise<void>((resolve) => {
      finishDraft = resolve;
    });
    const draftStarted = new Promise<void>((resolve) => {
      noteDraftStarted = resolve;
    });

    const draft = queue.enqueue(async () => {
      order.push('draft started');
      noteDraftStarted();
      await draftFinished;
      order.push('draft finished');
    });
    const removal = queue.enqueue(async () => {
      order.push('draft removed');
    });

    await draftStarted;
    expect(order).toEqual(['draft started']);
    finishDraft();
    await Promise.all([draft, removal]);
    expect(order).toEqual(['draft started', 'draft finished', 'draft removed']);
  });

  test('a failed write does not prevent the removal behind it', async () => {
    const queue = new ComposerDraftWriteQueue();
    const failed = queue.enqueue(async () => {
      throw new Error('offline');
    });
    const removal = queue.enqueue(async () => {});

    await expect(failed).rejects.toThrow('offline');
    await expect(removal).resolves.toBeUndefined();
  });
});
