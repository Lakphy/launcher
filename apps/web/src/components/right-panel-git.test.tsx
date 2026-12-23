import type { RepoStatus, WorkspaceOperation, WorkspaceResult } from '@launcher/client'
import { QueryClient, QueryClientProvider, defaultScheduler, notifyManager } from '@tanstack/react-query'
import { act, useState, type ReactNode } from 'react'
import { createRoot } from 'react-dom/client'
import { expect, onTestFinished, test, vi } from 'vitest'
import type { ActionMenuSection } from './primitives'
import { RightPanel, type RightPanelTab } from './right-panel'

// Exercise the real panel, query cache and daemon RPCs without browser layout,
// menu portals or viewport measurements.
vi.mock('@stylexjs/stylex', () => ({
  create: (styles: unknown) => styles,
  defineVars: (tokens: unknown) => tokens,
  props: () => ({}),
}))
const asks = vi.hoisted(() => ({ askConfirm: vi.fn(), askPath: vi.fn(), dialogs: null }))
vi.mock('./host-dialogs', () => ({ useHostDialogs: () => asks }))
vi.mock('./code-surfaces', () => ({
  CodeFileSurface: ({ contents, onChange }: { contents: string; onChange: (value: string) => void }) => (
    <button data-editor onClick={() => onChange(contents === 'disk version' ? 'unsaved draft' : 'disk version')}>
      {contents}
    </button>
  ),
  CodeDiffSurface: () => null,
}))
vi.mock('./markdown-view', () => ({ MarkdownView: () => null }))
vi.mock('./primitives/menu', () => ({
  ActionMenu: ({ sections }: { sections: ActionMenuSection[] }) => sections.flatMap(({ items }) =>
    items.map((item) => (
      <button key={item.id} disabled={item.disabled} onClick={item.onSelect}>{item.label}</button>
    )),
  ),
}))
vi.mock('react-virtuoso', () => ({
  Virtuoso: ({ data, itemContent }: {
    data: unknown[]
    itemContent: (index: number, item: unknown) => ReactNode
  }) => data.map((row, index) => <div key={index}>{itemContent(index, row)}</div>),
}))
vi.mock('@ui-sdk/react/toast', () => ({ toast: { success: vi.fn(), error: vi.fn() } }))
const client = vi.hoisted(() => ({
  request: vi.fn(), connected: true, generation: 1, daemonInfo: { instanceId: 'first', capabilities: ['versionedFiles'] },
}))
vi.mock('@/lib/daemon-context', () => ({
  useDaemon: () => ({ client, phase: 'connected', config: { address: 'host' } }),
}))

const cwd = '/project'
const repository = '/project/packages/nested'
const path = 'src/new file.ts'
const clean: RepoStatus = {
  branch: 'main', upstream: 'origin/main', divergence: [0, 1],
  staged: 0, unstaged: 0, uncommitted: 0,
  uncommitted_additions: 0, uncommitted_deletions: 0,
  unstaged_additions: 0, unstaged_deletions: 0,
  staged_additions: 0, staged_deletions: 0,
}

function pressSaveShortcut() {
  return act(async () => {
    window.dispatchEvent(new KeyboardEvent('keydown', { ctrlKey: true, key: 's' }))
  })
}

async function renderPanel(legacy = false, editPath = 'packages/nested/' + path, width = 500) {
  const state = { dirty: true, staged: false, available: true, disk: 'disk version', version: 'original' }
  const operations: WorkspaceOperation[] = []
  function respond(operation: WorkspaceOperation): WorkspaceResult {
    operations.push(operation)
    switch (operation.type) {
      case 'listTree':
        return { type: 'workingTree', entries: [] }
      case 'readTextFile':
        return legacy
          ? { type: 'textFile', content: state.disk }
          : { type: 'textFile', content: state.disk, version: state.version }
      case 'saveAs':
        return operation.expected_version === null
          ? { type: 'fileExists', version: 'other' }
          : { type: 'textFileWritten', version: 'copied' }
      case 'writeTextFile':
        if (operation.expected_version !== state.version) throw new Error('File changed on disk')
        state.disk = operation.content
        state.version = 'saved'
        return { type: 'textFileWritten', version: state.version }
      case 'inspectBranches': {
        if (legacy) return { type: 'branches', snapshot: null }
        const status = state.dirty
          ? {
            ...clean,
            uncommitted: 1,
            staged: Number(state.staged),
            unstaged: Number(!state.staged),
            uncommitted_additions: 1,
            staged_additions: Number(state.staged),
            unstaged_additions: Number(!state.staged),
          }
          : clean
        const entries = [{ root: cwd, status: clean }]
        if (state.available) entries.push({ root: repository, status })
        return { type: 'repositories', entries, incomplete: false }
      }
      case 'collectReviewDiff': {
        const changed = operation.repository === repository && state.dirty
        return {
          type: 'reviewDiff',
          data: {
            source: operation.source, patch: '', numstat: changed ? `1\t0\t${path}\n` : '',
            completeContext: true,
            stagedPaths: changed && state.staged ? [path] : [],
            unstagedPaths: changed && !state.staged ? [path] : [],
          },
        }
      }
      case 'setReviewFileStaged':
        state.staged = operation.staged
        return { type: 'ack' }
      case 'prepareDiscard':
        return { type: 'discardPlan', revision: 'current', paths: [path] }
      case 'discardReviewFile':
      case 'discardRepositoryChanges':
        state.dirty = false
        state.staged = false
        return { type: 'ack' }
      case 'fetch':
      case 'pull':
        return { type: 'ack' }
      default:
        throw new Error(`Unexpected operation: ${operation.type}`)
    }
  }
  client.request.mockImplementation(async ({ operation }: { operation: WorkspaceOperation }) => ({
    type: 'workspace', result: respond(operation),
  }))

  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  notifyManager.setScheduler(queueMicrotask)
  const queryClient = new QueryClient()
  const host = document.createElement('div')
  const root = createRoot(host)
  onTestFinished(() => {
    act(() => root.unmount())
    queryClient.clear()
    notifyManager.setScheduler(defaultScheduler)
    vi.unstubAllGlobals()
    client.request.mockReset()
  })
  const onPublish = vi.fn()
  function Panel({ workspace, active, canReview }: { workspace: string; active: boolean; canReview: boolean }) {
    const [activeId, setActiveId] = useState('git')
    const [tab, setTab] = useState<RightPanelTab>({ id: 'git', kind: 'diff', source: 'uncommitted' })
    return (
      <RightPanel
        active={active}
        canReview={canReview}
        width={width}
        cwd={workspace}
        tabs={[tab, { id: 'edit', kind: 'files', selectedPath: editPath }]}
        activeTabId={activeId}
        backgroundWork={[]}
        workspaceGit={{ root: cwd, branch: 'main', commit: vi.fn(), compare: vi.fn() }}
        onUpdateTab={(_, patch) => setTab((current) => ({ ...current, ...patch } as RightPanelTab))}
        onPublish={onPublish}
        onSelectTab={setActiveId}
        onCloseTab={vi.fn()}
        onAddTab={vi.fn()}
        onStopBackgroundWork={vi.fn()}
        onClosePanel={vi.fn()}
      />
    )
  }
  const showWorkspace = (workspace: string, active = true, canReview = true) => act(async () => root.render(
    <QueryClientProvider client={queryClient}>
      <Panel workspace={workspace} active={active} canReview={canReview} />
    </QueryClientProvider>,
  ))
  await showWorkspace(cwd)
  const button = (label: string) => Array.from(host.querySelectorAll('button'))
    .find((item) => item.textContent === label || item.getAttribute('aria-label') === label)
  const click = (label: string) => act(async () => button(label)!.click())
  if (!legacy) await click('packages/nested')
  return { state, host, operations, onPublish, button, click, showWorkspace, queryClient }
}

test('switching to a plain folder hides existing diff tabs and the add action', async () => {
  const { button, host, operations, showWorkspace } = await renderPanel()
  expect(button('Commit')).toBeDefined()
  operations.length = 0
  await showWorkspace('/plain', true, false)
  expect(host.textContent).not.toContain('Diff')
  expect(button('Commit')).toBeUndefined()
  expect(operations.map((operation) => operation.type)).not.toContain('collectReviewDiff')
  expect(operations.map((operation) => operation.type)).not.toContain('inspectBranches')
})

test('review only offers Git actions on the selected checkout, including branch comparison', async () => {
  const { click, host, operations, button, onPublish } = await renderPanel()
  expect(button('Commit or push')).toBeUndefined()
  expect(host.textContent?.match(/Compare branch/g)).toHaveLength(1)
  await click('Compare branch')
  expect(operations).toContainEqual({ type: 'collectReviewDiff', cwd, repository, source: 'branch' })
  await click('Commit')
  await click('Push')
  expect(onPublish.mock.calls).toEqual([[repository, false], [repository, true]])
})

test('staging refreshes the selected checkout and passes it to both publish actions', async () => {
  const { click, button, operations, onPublish } = await renderPanel()
  expect(button('+')?.title).toContain(repository)
  await click('+')
  expect(button('+')).toBeUndefined()
  await click('Commit')
  await click('Push')
  expect(onPublish.mock.calls).toEqual([[repository, false], [repository, true]])
  await click('−')
  expect(button('+')?.disabled).toBe(false)
  expect(operations.filter((op) => op.type === 'setReviewFileStaged')).toEqual([
    { type: 'setReviewFileStaged', cwd, repository, relative_path: path, staged: true },
    { type: 'setReviewFileStaged', cwd, repository, relative_path: path, staged: false },
  ])
})

test('a dirty checkout rejects pull, then fetch refreshes status and enables pull on the same checkout', async () => {
  const { click, button, operations, state } = await renderPanel()
  expect(button('Pull')?.getAttribute('aria-disabled')).toBe('true')
  await click('Pull')
  expect(operations.some((op) => op.type === 'pull')).toBe(false)
  state.dirty = false
  await click('Fetch')
  expect(button('Pull')?.getAttribute('aria-disabled')).toBe('false')
  await click('Pull')
  expect(operations.filter((op) => op.type === 'fetch' || op.type === 'pull')).toEqual([
    { type: 'fetch', cwd: repository }, { type: 'pull', cwd: repository },
  ])
})

test('refreshing a vanished checkout never changes the target back to the parent', async () => {
  const { click, button, operations, state, host } = await renderPanel()
  expect(button('Commit')?.disabled).toBe(false)
  state.available = false
  operations.length = 0
  await click('Refresh')
  expect(host.querySelector('[role="status"]')?.textContent).toContain('unavailable')
  for (const action of ['Commit', 'Push', 'Fetch', 'Pull', '+']) {
    expect(button(action)).toBeUndefined()
  }
  for (const operation of operations) {
    if (operation.type === 'collectReviewDiff') expect(operation.repository).toBe(repository)
  }
})


test('switching to review preserves unsaved edits and blocks a pull into the editor', async () => {
  const { state, host, click, button, operations } = await renderPanel()
  state.dirty = false
  await click('Refresh')
  expect(button('Pull')?.getAttribute('aria-disabled')).toBe('false')
  const tab = (index: number) => act(async () => {
    host.querySelectorAll<HTMLElement>('[role="tab"]')[index]!.click()
    await vi.dynamicImportSettled()
  })
  await tab(1)
  await act(async () => { await vi.dynamicImportSettled() })
  await click('disk version')
  await tab(0)
  expect(button('Pull')?.getAttribute('aria-disabled')).toBe('true')
  await click('Pull')
  expect(operations.some((op) => op.type === 'pull')).toBe(false)
  await tab(1)
  expect(host.querySelector('[data-editor]')?.textContent).toBe('unsaved draft')
})

test('an older daemon retains workspace diff without offering checkout writes', async () => {
  const { operations, button } = await renderPanel(true)
  expect(operations).toContainEqual({ type: 'collectReviewDiff', cwd, source: 'uncommitted' })
  for (const action of ['Commit', 'Push', 'Fetch', 'Pull', '+']) {
    expect(button(action)).toBeUndefined()
  }
})

test('a daemon without file versions exposes a read-only file', async () => {
  const { host, operations } = await renderPanel(true)
  await act(async () => host.querySelectorAll<HTMLElement>('[role="tab"]')[1]!.click())
  expect(host.querySelector('textarea')?.readOnly).toBe(true)
  expect(host.querySelector('textarea')?.value).toBe('disk version')
  expect(operations.some((op) => op.type === 'writeTextFile')).toBe(false)
})

test('an inactive session retains edits without refreshing the tree or file', async () => {
  const { host, operations, click, queryClient, showWorkspace } = await renderPanel()
  await act(async () => host.querySelectorAll<HTMLElement>('[role="tab"]')[1]!.click())
  await act(async () => { await vi.dynamicImportSettled() })
  await click('disk version')
  await showWorkspace(cwd, false)
  expect(host.querySelector('[data-editor]')).toBeNull()
  const reads = () => operations.filter((op) => ['readTextFile', 'listTree'].includes(op.type)).length
  const before = reads()
  await act(async () => { await queryClient.invalidateQueries() })
  expect(reads()).toBe(before)
  await showWorkspace(cwd)
  expect(reads()).toBeGreaterThan(before)
  expect(host.querySelector('[data-editor]')?.textContent).toBe('unsaved draft')
})

test('an external write between edit and save preserves both versions and blocks stale retries', async () => {
  const { click, host, operations, state } = await renderPanel()
  await act(async () => host.querySelectorAll<HTMLElement>('[role="tab"]')[1]!.click())
  await act(async () => { await vi.dynamicImportSettled() })
  await click('disk version')
  state.disk = 'external edit'
  state.version = 'changed'
  await pressSaveShortcut()
  expect(state.disk).toBe('external edit')
  expect(host.querySelector('textarea')?.value).toBe('unsaved draft')
  expect(host.querySelector('[role="alert"]')?.textContent).toContain('changed on disk')
  await pressSaveShortcut()
  expect(operations.filter((op) => op.type === 'writeTextFile')).toEqual([{
    type: 'writeTextFile', root: cwd, relative_path: 'packages/nested/' + path,
    content: 'unsaved draft', expected_version: 'original',
  }])
})

test('undo during save remains a local edit and the next save uses the acknowledged version', async () => {
  const { click, host, operations, state } = await renderPanel()
  await act(async () => host.querySelectorAll<HTMLElement>('[role="tab"]')[1]!.click())
  await act(async () => { await vi.dynamicImportSettled() })
  await click('disk version')
  let complete!: () => void
  client.request.mockImplementationOnce(() => new Promise((resolve) => {
    complete = () => resolve({ type: 'workspace', result: { type: 'textFileWritten', version: 'first' } })
  }))
  await pressSaveShortcut()
  await click('unsaved draft')
  state.version = 'first'
  await act(async () => complete())
  expect(host.querySelector('[data-editor]')?.textContent).toBe('disk version')
  await pressSaveShortcut()
  expect(operations).toContainEqual({
    type: 'writeTextFile', root: cwd, relative_path: 'packages/nested/' + path,
    content: 'disk version', expected_version: 'first',
  })
})

test('switching tabs during a lost save reply keeps the undo and prevents duplicate writes', async () => {
  const { click, host, operations, state } = await renderPanel()
  const selectTab = (index: number) =>
    act(async () => host.querySelectorAll<HTMLElement>('[role="tab"]')[index]!.click())
  await selectTab(1)
  await act(async () => { await vi.dynamicImportSettled() })
  await click('disk version')
  let disconnect!: () => void
  client.request.mockImplementationOnce(() => new Promise((_, reject) => {
    disconnect = () => reject(new Error('Disconnected after save'))
  }))
  await pressSaveShortcut()
  await selectTab(0)
  await selectTab(1)
  await pressSaveShortcut()
  expect(operations.some((op) => op.type === 'writeTextFile')).toBe(false)
  await click('unsaved draft')
  state.disk = 'unsaved draft'
  state.version = 'changed'
  await act(async () => disconnect())
  expect(host.querySelector('textarea')?.value).toBe('disk version')
  expect(host.querySelector('[role="alert"]')?.textContent).toContain('changed on disk')
  await pressSaveShortcut()
  expect(operations.some((op) => op.type === 'writeTextFile')).toBe(false)
})

test('the first edit preserves focus and replacing the host protects even a matching checkout', async () => {
  const { click, host, operations, showWorkspace } = await renderPanel()
  await act(async () => host.querySelectorAll<HTMLElement>('[role="tab"]')[1]!.click())
  await act(async () => { await vi.dynamicImportSettled() })
  const editor = host.querySelector('[data-editor]')
  await click('disk version')
  expect(host.querySelector('[data-editor]')).toBe(editor)
  try {
    client.daemonInfo.instanceId = 'replacement'
    await showWorkspace(cwd)
    expect(host.querySelector('textarea')?.value).toBe('unsaved draft')
    await pressSaveShortcut()
    expect(operations.some((op) => op.type === 'writeTextFile')).toBe(false)
  } finally {
    client.daemonInfo.instanceId = 'first'
  }
})

test('a new worktree never receives a pending edit from the previous checkout', async () => {
  const { click, host, operations, showWorkspace } = await renderPanel()
  await act(async () => host.querySelectorAll<HTMLElement>('[role="tab"]')[1]!.click())
  await act(async () => { await vi.dynamicImportSettled() })
  await click('disk version')
  await showWorkspace('/another/worktree')
  const original = host.querySelector('textarea')
  expect(original?.readOnly).toBe(true)
  expect(original?.value).toBe('unsaved draft')
  expect(host.querySelector('[role="alert"]')?.textContent).toContain('workspace changed')
  await pressSaveShortcut()
  expect(operations.some((op) => op.type === 'writeTextFile')).toBe(false)
  await showWorkspace(cwd)
  expect(host.querySelector('[data-editor]')?.textContent).toBe('unsaved draft')
})

test('a second session protects edits to the same checkout across worktree changes', async () => {
  const first = await renderPanel()
  const second = await renderPanel()
  second.state.dirty = false
  await second.click('Refresh')
  expect(second.button('Pull')?.getAttribute('aria-disabled')).toBe('false')
  await act(async () => first.host.querySelectorAll<HTMLElement>('[role="tab"]')[1]!.click())
  await act(async () => { await vi.dynamicImportSettled() })
  await first.click('disk version')
  expect(second.button('Pull')?.getAttribute('aria-disabled')).toBe('true')
  // Moving the editing session keeps the unsaved draft bound to its old checkout.
  await first.showWorkspace('/unrelated')
  expect(second.button('Pull')?.getAttribute('aria-disabled')).toBe('true')
  await first.showWorkspace(cwd)
})

test('discarding a single file or all repository changes requires confirmation and updates status', async () => {
  const confirm = asks.askConfirm.mockResolvedValueOnce(false).mockResolvedValueOnce(true)
  const { click, button, operations, state } = await renderPanel()
  const discardFileLabel = `Discard all changes in ${path} · ${repository}`
  expect(button(discardFileLabel)).toBeDefined()
  await click(discardFileLabel)
  expect(operations.some((op) => op.type === 'discardReviewFile')).toBe(false)
  await click(discardFileLabel)
  expect(operations).toContainEqual({
    type: 'discardReviewFile',
    expected_revision: 'current',
    cwd,
    repository,
    relative_path: path,
    scope: 'all',
  })
  expect(state.dirty).toBe(false)

  state.dirty = true
  await click('Refresh')
  confirm.mockResolvedValueOnce(true)
  const discardAllLabel = 'Discard all uncommitted changes in packages/nested'
  expect(button(discardAllLabel)).toBeDefined()
  await click(discardAllLabel)
  expect(operations).toContainEqual({
    type: 'discardRepositoryChanges',
    expected_revision: 'current',
    cwd,
    repository,
    scope: 'all',
  })
  expect(state.dirty).toBe(false)
})


test('a narrow panel can save a conflicting draft elsewhere and cancellation preserves the destination', async () => {
  client.daemonInfo.capabilities.push('hostWorkspace')
  onTestFinished(() => { client.daemonInfo.capabilities.pop() })
  const { click, host, operations, state } = await renderPanel(false, 'readme.txt', 280)
  await act(async () => host.querySelectorAll<HTMLElement>('[role="tab"]')[1]!.click())
  await act(async () => { await vi.dynamicImportSettled() })
  expect(host.querySelector('[role="separator"]')).toBeNull()
  await click('disk version')
  state.disk = 'changed by another client'
  state.version = 'newer'
  await pressSaveShortcut()
  asks.askPath.mockResolvedValueOnce('copy.md').mockResolvedValueOnce('copy.md')
  asks.askConfirm.mockResolvedValueOnce(false).mockResolvedValueOnce(true)
  await click('Save as…')
  const copies = () => operations.filter((op) => op.type === 'saveAs')
  expect(copies().map((op) => op.expected_version)).toEqual([null])
  await click('Save as…')
  expect(copies().map((op) => op.expected_version)).toEqual([null, null, 'other'])
  expect(copies().at(-1)).toMatchObject({ relative_path: 'copy.md', content: 'unsaved draft' })
  expect(state.disk).toBe('changed by another client')
  expect(host.querySelector('textarea')?.value).toBe('unsaved draft')
})
