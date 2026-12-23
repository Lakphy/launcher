import { hostFileOwner, type CommitSnapshot, type DiscardScope, type LauncherClient,
  type WorkspaceOperation, type WorkspaceResult } from '@launcher/client';

type CommitAction = 'commit' | 'commitPush' | 'push';
export type Confirmation =
  | { action: CommitAction; snapshot: CommitSnapshot; message: string }
  | { action: 'discard'; scope: DiscardScope; paths: string[] };

type Write = Extract<WorkspaceOperation, {
  type: 'reviewCommit' | 'reviewPush' | 'discardReviewFile' | 'discardRepositoryChanges'
}>;

export type IndexEntry = { path: string; staged: boolean; unstaged: boolean };

export class GitReviewError extends Error {}

/** Diagnostics from Git or a remote hook can contain a credential-bearing URL. */
export function gitReviewFailure(error: unknown) {
  if (error instanceof GitReviewError) return error.message;
  const detail = error instanceof Error ? error.message : String(error);
  if (/changed (since inspection|after confirmation)|Selected file changed/.test(detail)) {
    return 'The branch, destination or changes have changed. Review them again before confirming.';
  }
  if (detail.includes('Git operation already in progress')) return 'Another Git operation is in progress.';
  if (detail.includes('selected repository')) return 'The selected repository is unavailable.';
  if (detail.includes('no staged changes')) return 'Stage changes before committing.';
  if (detail.includes('conflicting changes')) return 'Resolve conflicts before continuing.';
  if (/timed out|timeout|connection lost/i.test(detail)) {
    return 'The host did not confirm the result. Check the repository before retrying.';
  }
  return 'Git could not complete this operation. Check the latest changes before retrying.';
}

const unavailable = () => new GitReviewError('The workspace changed. Refresh the review.');
const checkPath = (path: string) => {
  if (!path || path.includes('\uFFFD')) throw unavailable();
};

/** One checkout in one open review. A user confirmation consumes the exact
 * operation prepared by the host, never a mutable field or a parsed diff label. */
export class GitReview {
  private readonly generation: number;
  private readonly owner: string;
  private readonly target: { cwd: string; repository: string };
  private pending?: { confirmation: Confirmation; operation: Write };
  private retry?: CommitSnapshot;
  private sequence = 0;

  constructor(
    private client: LauncherClient,
    cwd: string,
    repository: string,
    private active: () => boolean,
  ) {
    this.generation = client.generation;
    this.owner = hostFileOwner(client);
    this.target = { cwd, repository };
  }

  get pushOnly() { return Boolean(this.retry); }

  current() {
    return this.active() && this.client.connected && this.client.generation === this.generation &&
      hostFileOwner(this.client) === this.owner;
  }

  cancel() {
    this.sequence++;
    this.pending = undefined;
  }

  private async request(operation: WorkspaceOperation): Promise<WorkspaceResult> {
    if (!this.current()) throw unavailable();
    const token = this.sequence;
    const reply = await this.client.request({ type: 'workspace', operation });
    if (token !== this.sequence || !this.current() || reply.type !== 'workspace') throw unavailable();
    return reply.result;
  }

  async changes(): Promise<IndexEntry[]> {
    const result = await this.request({ type: 'collectReviewDiff', ...this.target, source: 'uncommitted' });
    if (result.type !== 'reviewDiff' || !result.data.stagedPaths || !result.data.unstagedPaths) {
      throw new GitReviewError('Update the daemon to manage changes.');
    }
    // Partially staged files can cancel out in a patch. Only these two lists
    // contain the exact names and both possible actions in that case.
    const staged = new Set(result.data.stagedPaths);
    const unstaged = new Set(result.data.unstagedPaths);
    return Array.from(new Set([...staged, ...unstaged]), path => ({
      path, staged: staged.has(path), unstaged: unstaged.has(path),
    }));
  }

  async stage(path: string, staged: boolean) {
    this.cancel();
    checkPath(path);
    if (this.retry) throw unavailable();
    const result = await this.request({ type: 'setReviewFileStaged', ...this.target, relative_path: path, staged });
    if (result.type !== 'ack') throw unavailable();
  }

  async prepareDiscard(path: string | null, scope: DiscardScope) {
    this.cancel();
    if (this.retry) throw unavailable();
    if (path !== null) checkPath(path);
    const plan = await this.request({ type: 'prepareDiscard', ...this.target, relative_path: path, scope });
    if (plan.type !== 'discardPlan' || !plan.revision || !plan.paths.length ||
        (path !== null && (plan.paths.length !== 1 || plan.paths[0] !== path))) throw unavailable();
    plan.paths.forEach(checkPath);
    const confirmation: Confirmation = { action: 'discard', scope, paths: plan.paths };
    const guard = { ...this.target, scope, expected_revision: plan.revision };
    this.pending = { confirmation, operation: path === null
      ? { type: 'discardRepositoryChanges', ...guard }
      : { type: 'discardReviewFile', ...guard, relative_path: path } };
    return confirmation;
  }

  async prepareCommit(action: CommitAction, text: string) {
    this.cancel();
    const message = text.trim();
    if (action !== 'push' && (this.retry || !message)) throw unavailable();
    const result = await this.request({ type: 'inspectCommit', ...this.target });
    if (result.type !== 'commitSnapshot' || !result.snapshot.revision) {
      throw new GitReviewError('Update the daemon to use guarded Git operations.');
    }
    const snapshot = result.snapshot;
    if (this.retry && (snapshot.branch !== this.retry.branch ||
        snapshot.push_destination !== this.retry.push_destination)) {
      throw new GitReviewError('The push target changed. Review the new target before pushing.');
    }
    if (action !== 'push' && !snapshot.has_staged) throw new GitReviewError('Stage changes before committing.');
    if ((action === 'push' && !snapshot.can_push) || (action !== 'commit' && !snapshot.push_destination)) {
      throw new GitReviewError('There is no available push destination or commit to push.');
    }
    const confirmation: Confirmation = { action, snapshot, message: action === 'push' ? '' : message };
    const guard = { ...this.target, expected_revision: snapshot.revision };
    this.pending = { confirmation, operation: action === 'push'
      ? { type: 'reviewPush', ...guard }
      : { type: 'reviewCommit', ...guard, message, push: action === 'commitPush' } };
    return confirmation;
  }

  async apply(confirmation: Confirmation) {
    const pending = this.pending;
    if (!pending || confirmation !== pending.confirmation) throw unavailable();
    this.cancel();
    const result = await this.request(pending.operation);
    if (result.type === 'commitPushFailed' && confirmation.action === 'commitPush') {
      this.retry = confirmation.snapshot;
      return result.target_changed ? 'pushTargetChanged' : 'pushFailed';
    }
    if (result.type !== 'ack') throw unavailable();
    this.retry = undefined;
    return 'done';
  }
}
