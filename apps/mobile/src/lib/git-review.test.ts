import { expect, test } from 'bun:test';
import type { CommitSnapshot, LauncherClient, WorkspaceOperation, WorkspaceResult } from '@launcher/client';
import { GitReview, gitReviewFailure } from './git-review';

const cwd = 'C:\\team\\repo\\app';
const repository = 'C:\\team\\repo';
const target = { cwd, repository };
const snapshot: CommitSnapshot = {
  branch: 'main', additions: 2, deletions: 1, staged_additions: 2, staged_deletions: 1,
  has_staged: true, has_unstaged: false, can_push: true, push_destination: 'origin/main', revision: 'before',
};
const ack = { type: 'ack' } as const;

function fixture(...results: WorkspaceResult[]) {
  const operations: WorkspaceOperation[] = [];
  let active = true;
  const socket = {
    generation: 3, connected: true, daemonInfo: { instanceId: 'a' },
    request: async ({ operation }: { operation: WorkspaceOperation }) => {
      operations.push(operation);
      const result = results.shift();
      if (!result) throw new Error('Unexpected request');
      return { type: 'workspace', result };
    },
  };
  const git = new GitReview(socket as unknown as LauncherClient, cwd, repository, () => active);
  return { git, socket, operations, leave() { active = false; } };
}

test('inspection is mandatory, confirmation is single use and a failed push cannot repeat the commit', async () => {
  const { git, operations } = fixture(
    { type: 'commitSnapshot', snapshot }, { type: 'commitPushFailed', target_changed: false },
    { type: 'commitSnapshot', snapshot: { ...snapshot, revision: 'after' } }, ack,
  );
  const commit = await git.prepareCommit('commitPush', 'change');
  expect(operations).toEqual([{ type: 'inspectCommit', ...target }]);
  expect(await git.apply(commit)).toBe('pushFailed');
  expect(git.pushOnly).toBe(true);
  await expect(git.apply(commit)).rejects.toThrow();
  await expect(git.prepareCommit('commitPush', 'change')).rejects.toThrow();
  const push = await git.prepareCommit('push', '');
  expect(await git.apply(push)).toBe('done');
  expect(operations).toEqual([
    { type: 'inspectCommit', ...target },
    { type: 'reviewCommit', ...target, message: 'change', push: true, expected_revision: 'before' },
    { type: 'inspectCommit', ...target },
    { type: 'reviewPush', ...target, expected_revision: 'after' },
  ]);
});

test('no unguarded commit, wrong push target, or fallback to a parent checkout', async () => {
  const old = fixture({ type: 'commitSnapshot', snapshot: { ...snapshot, revision: undefined } });
  await expect(old.git.prepareCommit('commit', 'message')).rejects.toThrow();
  expect(old.operations).toHaveLength(1);
  const { git, operations } = fixture(
    { type: 'commitSnapshot', snapshot }, { type: 'commitPushFailed', target_changed: true },
    { type: 'commitSnapshot', snapshot: { ...snapshot, push_destination: 'other/main' } },
  );
  expect(await git.apply(await git.prepareCommit('commitPush', 'message'))).toBe('pushTargetChanged');
  await expect(git.prepareCommit('push', '')).rejects.toThrow('target changed');
  expect(operations).toHaveLength(3);
});

test('discards use literal host paths and revision, including partial staging and repository scope', async () => {
  const name = 'docs/a [*] #1\n.md';
  const { git, operations } = fixture(
    { type: 'reviewDiff', data: { source: 'uncommitted', patch: '', numstat: '', completeContext: true,
      stagedPaths: [name], unstagedPaths: [name] } },
    { type: 'discardPlan', paths: [name], revision: 'single' }, ack,
    { type: 'discardPlan', paths: [name, 'another'], revision: 'all' }, ack,
  );
  expect(await git.changes()).toEqual([{ path: name, staged: true, unstaged: true }]);
  const file = await git.prepareDiscard(name, 'unstaged');
  expect(file.paths).toEqual([name]);
  await git.apply(file);
  const all = await git.prepareDiscard(null, 'all');
  expect(all.paths).toEqual([name, 'another']);
  await git.apply(all);
  expect(operations.slice(1)).toEqual([
    { type: 'prepareDiscard', ...target, relative_path: name, scope: 'unstaged' },
    { type: 'discardReviewFile', ...target, relative_path: name, scope: 'unstaged', expected_revision: 'single' },
    { type: 'prepareDiscard', ...target, relative_path: null, scope: 'all' },
    { type: 'discardRepositoryChanges', ...target, scope: 'all', expected_revision: 'all' },
  ]);
});

test('a host, generation, workspace change or cancellation invalidates a confirmation and a pending inspection', async () => {
  for (const action of ['host', 'generation', 'leave', 'cancel']) {
    const { socket, leave, git, operations } = fixture({ type: 'discardPlan', paths: ['f'], revision: 'r' });
    const preview = await git.prepareDiscard('f', 'all');
    switch (action) {
      case 'host': socket.daemonInfo.instanceId = 'b'; break;
      case 'generation': socket.generation++; break;
      case 'leave': leave(); break;
      case 'cancel': git.cancel(); break;
    }
    await expect(git.apply(preview)).rejects.toThrow();
    expect(operations).toHaveLength(1);
  }
  const { git, leave, operations } = fixture({ type: 'commitSnapshot', snapshot });
  const pending = git.prepareCommit('commit', 'message');
  leave();
  await expect(pending).rejects.toThrow();
  expect(operations).toHaveLength(1);
});

test('reject ambiguous or substituted filenames before requesting a discard', async () => {
  const { git, operations } = fixture({ type: 'discardPlan', paths: ['other'], revision: 'r' });
  await expect(git.prepareDiscard('a\ufffd', 'all')).rejects.toThrow();
  await expect(git.prepareDiscard('f', 'all')).rejects.toThrow();
  expect(operations).toHaveLength(1);
});

test('show actionable failures without leaking URLs or provider credentials', () => {
  const remote = 'https://account:secret@example.invalid/repo';
  expect(gitReviewFailure(new Error('Changes or branch changed after confirmation. ' + remote))).toContain('Review');
  expect(gitReviewFailure(new Error('operation timed out ' + remote))).toContain('before retrying');
  expect(gitReviewFailure(new Error('push failed ' + remote))).not.toContain('secret');
});
