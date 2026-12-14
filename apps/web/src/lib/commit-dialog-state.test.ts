import type { CommitSnapshot } from '@launcher/client'
import { describe, expect, it } from 'vitest'
import { commitControls, commitFailure, commitPreviewMismatch, commitSucceededBeforePush } from './commit-dialog-state'

const repo = '/project/packages/nested'
const staged: CommitSnapshot = {
  branch: 'topic',
  additions: 25,
  deletions: 8,
  staged_additions: 3,
  staged_deletions: 2,
  has_staged: true,
  has_unstaged: true,
  can_push: false,
  push_destination: 'origin/topic',
}

describe('commit dialog actions', () => {
  it('blocks every action until inspection returns', () => {
    for (const repository of [null, repo]) {
      expect(commitControls(null, repository, true, false)).toMatchObject({
        commit: false, commitPush: false, push: false,
      })
    }
  })

  it('keeps the ordinary workspace selection and its totals', () => {
    const unstaged = { ...staged, has_staged: false, push_destination: undefined }
    expect(commitControls(unstaged, null, true, false)).toMatchObject({
      commit: true, commitPush: true, additions: 25, deletions: 8,
    })
    expect(commitControls(unstaged, null, false, false).commit).toBe(false)
    expect(commitControls({ ...unstaged, can_push: true }, null, false, false).push).toBe(true)
  })

  it('only permits staged changes on a selected checkout, even with a stale checkbox value', () => {
    expect(commitControls(staged, repo, true, false)).toMatchObject({
      includeUnstaged: false, additions: 3, deletions: 2, commit: true, commitPush: true,
      destination: 'origin/topic', push: false,
    })
    expect(commitControls({ ...staged, has_staged: false }, repo, true, false)).toMatchObject({
      commit: false, commitPush: false,
    })
  })

  it('requires a known review destination and permits publishing the first commit', () => {
    const unconfigured = { ...staged, can_push: true, push_destination: undefined }
    expect(commitControls(unconfigured, repo, false, false).commitPush).toBe(false)
    expect(commitControls(unconfigured, repo, false, true).push).toBe(false)
    expect(commitControls(staged, repo, false, false).commitPush).toBe(true)
    expect(commitControls(staged, repo, false, true).push).toBe(false)
  })

  it('only offers ordinary Commit and push without a destination to legacy daemons', () => {
    const snapshot = { ...staged, revision: 'opaque' }
    expect(commitControls(snapshot, null, false, false)).toMatchObject({
      destination: 'origin/topic', commitPush: true,
    })
    const detached = { ...snapshot, push_destination: undefined }
    expect(commitControls(detached, null, false, false)).toMatchObject({
      commit: true, commitPush: false, push: false,
    })
    expect(commitControls({ ...detached, revision: undefined }, null, false, false).commitPush).toBe(true)
  })

  it('compares selected changes, push availability and immutable confirmation tokens', () => {
    const changed = { ...staged, additions: 27 }
    expect(commitPreviewMismatch(staged, changed, 'commit', false)).toBeNull()
    expect(commitPreviewMismatch(staged, changed, 'commit', true)).toBe('commit.changes_changed')
    expect(commitPreviewMismatch(staged, { ...changed, staged_deletions: 3 }, 'commit', false))
      .toBe('commit.changes_changed')
    expect(commitPreviewMismatch({ ...staged, can_push: true }, staged, 'push', false))
      .toBe('commit.push_unavailable')
    expect(commitPreviewMismatch({ ...staged, revision: 'first' }, { ...staged, revision: 'next' }, 'commit', true))
      .toBe('commit.target_changed')
    expect(commitPreviewMismatch({ ...staged, revision: 'first' }, staged, 'commit', true))
      .toBe('commit.target_changed')
  })

  it('only retries the push after a partial success, even if someone stages more changes', () => {
    const reason = commitFailure('commitPush', new Error('commit succeeded but push failed'))
    expect(reason).toBe('commit.push_failed_after_commit')
    const retry = commitControls({ ...staged, can_push: true }, repo, false, true)
    expect(retry).toMatchObject({ commit: false, commitPush: false, push: true })
    expect(commitFailure('commitPush', new Error('Git commit failed'))).toBe('commit.commit_failed')
    const moved = new Error('commit succeeded but push failed: Git target changed since inspection')
    expect(commitSucceededBeforePush('commitPush', moved)).toBe(true)
    expect(commitFailure('commitPush', moved)).toBe('commit.target_changed')
  })

  it('distinguishes unavailable repositories and never prints unfiltered Git errors', () => {
    expect(commitFailure('commit', new Error('there are no staged changes to commit'))).toBe('commit.stage_first')
    expect(commitFailure('commit', new Error('the selected repository is no longer available'))).toBe('repositories.unavailable')
    expect(commitFailure('push', new Error('failed to access https://example.test/private'))).toBe('commit.push_failed')
    expect(commitFailure('push', new Error('Git operation already in progress'))).toBe('repositories.busy')
  })
})
