import type { Repository, ReviewDiffData, ReviewDiffSource } from '@launcher/client'
import { expect, test } from 'vitest'
import {
  containsWorkspace,
  pullBlockedReason,
  repositoryLabel,
  reviewCommitTarget,
  reviewFiles,
  reviewRepository,
  syncFailure,
} from './git-review'

const status = {
  branch: 'main', upstream: 'origin/main', divergence: null,
  staged: 0, unstaged: 0, uncommitted: 0,
  uncommitted_additions: 0, uncommitted_deletions: 0,
  unstaged_additions: 0, unstaged_deletions: 0,
  staged_additions: 0, staged_deletions: 0,
}
const root: Repository = { root: '/project', status }
const child: Repository = { root: '/project/packages/lib', status }

test('keeps the selected checkout even with a parent or an unavailable status', () => {
  expect(reviewRepository([child, root], '/project/src', undefined)).toBe(root)
  expect(reviewRepository([root, child], '/project', child.root)).toBe(child)
  expect(reviewRepository([root], '/project', child.root)).toBeUndefined()
  expect(reviewRepository([child], '/project', undefined)).toBe(child)
  expect(reviewRepository([{ ...root, status: null }, child], '/project', undefined)?.root)
    .toBe(root.root)
  expect(repositoryLabel('/project/', child.root)).toBe('packages/lib')
  expect(repositoryLabel('/project/src', root.root)).toBe('project')
})

test('workspace membership respects path boundaries', () => {
  expect(containsWorkspace('/project', '/project-backup')).toBe(false)
  expect(containsWorkspace('/project/', '/project/src')).toBe(true)
})

test('review publishes only the selected checkout and allows legacy workspace comparison', () => {
  expect(reviewCommitTarget(null, root.root, root.root, undefined)).toEqual({})
  expect(reviewCommitTarget(null, root.root, child.root, undefined)).toBeUndefined()
  expect(reviewCommitTarget(null, root.root, root.root, child.root)).toBeUndefined()
  expect(reviewCommitTarget(undefined, root.root, undefined, undefined)).toBeUndefined()
  expect(reviewCommitTarget([root], root.root, child.root, undefined)).toBeUndefined()
  expect(reviewCommitTarget([root, child], root.root, child.root, root.root)).toBeUndefined()
  expect(reviewCommitTarget([child], undefined, undefined, undefined)).toBeUndefined()
  expect(reviewCommitTarget([child], undefined, child.root, undefined)).toEqual({ repository: child.root })
  expect(reviewCommitTarget([root, child], root.root, undefined, undefined)).toEqual({ repository: root.root })
})

test('pull requires a known upstream and a clean checkout and editor', () => {
  expect(pullBlockedReason(status, false)).toBeNull()
  expect(pullBlockedReason(null, false)).toBe('repositories.unavailable')
  expect(pullBlockedReason(status, true)).toBe('repositories.save_first')
  expect(pullBlockedReason({ ...status, uncommitted: 1 }, false)).toBe('repositories.clean_required')
  expect(pullBlockedReason({ ...status, upstream: null }, false)).toBe('repositories.upstream_required')
  expect(syncFailure(new Error('Git pull cannot fast-forward'))).toBe('repositories.diverged')
  expect(syncFailure(new Error('Git operation timed out'))).toBe('repositories.timeout')
  expect(syncFailure(new Error('https://token@host.com/secret'))).toBe('repositories.sync_failed')
})

function data(source: ReviewDiffSource): ReviewDiffData {
  return {
    source, numstat: '1\t2\tsame.ts\n', patch: '', completeContext: true,
    stagedPaths: ['same.ts', 'cancelled.ts'], unstagedPaths: ['same.ts', 'cancelled.ts'],
  }
}

test('partial staging offers both actions even for an empty HEAD-to-worktree diff', () => {
  const combined = reviewFiles([], data('uncommitted'))
  expect(combined.map(({ path, canStage, canUnstage, canDiscard }) => [path, canStage, canUnstage, canDiscard]))
    .toEqual([['same.ts', true, true, true], ['cancelled.ts', true, true, true]])
  expect(reviewFiles([], data('staged'))).toMatchObject([{ canStage: false, canUnstage: true, canDiscard: true }])
  expect(reviewFiles([], data('unstaged'))).toMatchObject([{ canStage: true, canUnstage: false, canDiscard: true }])
  for (const source of ['branch', 'committed'] as const) {
    expect(reviewFiles([], data(source))).toMatchObject([{ canStage: false, canUnstage: false, canDiscard: false }])
  }
})

test('only literal daemon paths are actionable, including quoted names and truncated patches', () => {
  const result = reviewFiles([{ id: 'old', path: 'wrong.ts', status: 'A' }], {
    ...data('unstaged'),
    numstat: '1\t1\t"目录/a\\tb\\n\\\\\\".ts"\n-\t-\t"image\\177.bin"\n0\t0\tbad\uFFFD\n',
    completeContext: false,
  })
  expect(result).toMatchObject([
    { path: '目录/a\tb\n\\".ts', canStage: true },
    { path: 'image\x7f.bin', status: 'B', canStage: true },
    { path: 'bad\uFFFD', canStage: false },
  ])
})
